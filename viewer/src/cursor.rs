//! 指针的本地绘制（v0.4.5）。
//!
//! 客户端从这一版起声明 `FLAG_CURSOR_CHANNEL`，指针不再由主机画进视频帧，
//! 而是主机把「位置 + 形状编号」单独发过来，由这里按屏幕尺寸实时画出来。
//!
//! 为什么值得这么改：烤进帧里的箭头，刷新率等于帧率（30 或 60 Hz），
//! 延迟等于编码 + 网络 + 解码 + 渲染，甩鼠标时副屏上的箭头明显慢半拍。
//! 走独立通道后，箭头只在本地重绘，成本是一次多边形填充。
//!
//! 形状沿用 Windows 标准光标的几何（与安卓端 `CursorVectors.kt` 同一套
//! 32×32 单位坐标），所以两端看起来是同一支箭头，不会一端像 Windows、
//! 一端像某个 App 的图标。
//!
//! 填充用 ear-clipping 自己三角化，而不是 `Shape::convex_polygon`：箭头、
//! 双向箭头、手形都不是凸多边形，直接交给 egui 会被当成凸包，形状会糊成
//! 一块。描边用 `Shape::closed_line`，它对任意简单多边形都正确。

use std::collections::HashMap;

use egui::{Align2, Color32, FontId, Mesh, Pos2, Rect, Shape, Stroke};

use crate::protocol::CursorUpdate;

/// Windows 指针的深色轮廓。白心 + 这个描边，在亮桌面和暗桌面上都看得清。
const INK: Color32 = Color32::from_rgb(0x1a, 0x1a, 0x1a);
const BODY: Color32 = Color32::WHITE;
/// 形状表用的单位方框。
const BOX: f32 = 32.0;
/// 禁止通行那一支用的是红色，不是深灰。
const RED: Color32 = Color32::from_rgb(0xd3, 0x2f, 0x2f);

/// 视频画面在面板里占的矩形：等比缩放、居中、不放大。
///
/// 这个函数是「画面画在哪」和「指针映到哪」的**唯一**依据，两处必须用同一个
/// 矩形。v0.4.5 的偏移 bug 就是没做到这点：那时画面用 `ui.add(Image)` 画，
/// 矩形取 `Response::rect` —— 但 `centered_and_justified` 是两端 justify 的
/// 布局，控件分到的是整个面板，`Response::rect` 返回的也是整个面板，而画面
/// 实际居中画在中间一条（上下留黑边）。指针按面板高度换算，越靠下偏得越多
/// （实测面板 1200x800、画面 1200x637.8，底部偏差 81 点）。v0.4.6 起画面也
/// 用 painter 按这个矩形贴，两边不可能再对不上。
pub fn fit_rect(area: Rect, native: egui::Vec2) -> Rect {
    if native.x <= 0.0 || native.y <= 0.0 {
        return area;
    }
    // 等比缩放铺满：既缩小也放大。以前这里有个 `.min(1.0)` 禁止放大，结果
    // 观看端 2K 全屏连 1K 主机时，1920x1080 的画面按原尺寸画在 2560x1440
    // 正中、四周一圈黑边，看起来就像「全屏铺不满」。放开后小画面会等比放大
    // 到刚好装满窗口（保持宽高比，不会拉伸变形；比例不一致时留细边）。
    // 放大只是着色器采样，没有额外 CPU/网络开销。v0.8.5。
    let scale = (area.width() / native.x).min(area.height() / native.y);
    Rect::from_center_size(area.center(), native * scale)
}

/// 归一化指针坐标（相对采集帧）→ 屏幕上的点。
///
/// 越界坐标压到 0..1：指针在隔壁屏时主机发来的就是这个越界值，压在边上正好
/// 是 Windows 在屏幕最后一列只露出箭头尖的样子（v0.8.0）。
pub fn map_pointer(rect: Rect, x: f32, y: f32) -> Pos2 {
    Pos2::new(
        rect.left() + x.clamp(0.0, 1.0) * rect.width(),
        rect.top() + y.clamp(0.0, 1.0) * rect.height(),
    )
}

pub struct CursorRenderer {
    /// 三角化结果按（形状, 第几个实心多边形）缓存：单位坐标的拓扑和尺寸无关，
    /// 算一次就够。同一个形状可能有多个实心块（人形是头 + 身体），所以键里
    /// 必须带块序号，否则第二块会拿到第一块的三角形。
    tris: HashMap<(u8, usize), Vec<[u32; 3]>>,
    /// 主机发来的位图（自定义主题光标）缓存，键是指纹。
    bitmap: Option<(u64, egui::TextureHandle)>,
    /// 最近一条带位图的指针形状。主机只在形状变化时随报文发一次位图，
    /// 后续报文里 `image` 都是 `None`，要沿用它才不会退化成标准箭头。
    last_image: Option<crate::protocol::CursorImage>,
    /// 上一次打日志用的画面矩形。窗口缩放、切全屏后会变，变了才记一行，
    /// 免得每帧刷屏。排查「指针偏了」时这行是唯一的量化依据。
    last_rect: Option<Rect>,
}

impl Default for CursorRenderer {
    fn default() -> Self {
        Self {
            tris: HashMap::new(),
            bitmap: None,
            last_image: None,
            last_rect: None,
        }
    }
}

/// 一笔绘制指令，坐标都在 32×32 的单位方框里。
enum Prim {
    /// 实心形状：白心 + 深色描边。
    Solid(Vec<Pos2>, f32),
    /// 线条：深色打底、白色压在中间，两端是平的（Windows 的 I 形光标就是这样）。
    Line(Vec<Pos2>, f32),
    /// 纯色细线，用来补形状内部的骨架（沙漏的上下沿、四向箭头的十字），
    /// 或者画禁止光标那道红杠。
    Ink(Vec<Pos2>, f32, Color32),
    /// 圆环（禁止通行）。
    Ring(Pos2, f32, f32, Color32),
    /// 文字（帮助光标上的问号）。
    Text(&'static str, Pos2, f32),
}

impl CursorRenderer {
    /// 在当前画面上画指针。`rect` 是视频画面在窗口里占的矩形。
    ///
    /// 三个「不画」的情况：
    /// * Windows 根本没在显示指针（锁屏、全屏视频、UAC）；
    /// * 正在拖动/缩放窗口 —— 这时 DWM 会把真光标合成进画面，我们再画一支
    ///   就是双箭头（安卓端 0.3.31 踩过同一个坑）；
    /// * 还没收到过任何指针报文。
    ///
    /// 「指针在隔壁屏」不在其中：那时位置会越过 0..1，箭头被压到边上、再补一个
    /// 朝外的三角，于是它是"走过去了"而不是"消失了"（v0.8.0）。
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: Rect,
        cursor: &CursorUpdate,
    ) {
        if !cursor.visible || rect.width() < 4.0 {
            return;
        }
        // 主机正在拖/缩放窗口时 DWM 已经把真光标合成进画面，再画一支就是双
        // 箭头（安卓端 0.3.31 踩过同一个坑）。但指针跑到隔壁屏时画面里根本
        // 没有光标 —— 那正是最需要提示的一刻，所以这种情况照画（v0.8.1）。
        if cursor.dragging && cursor.away == 0 {
            return;
        }
        // 尺寸跟屏幕走，不跟画面分辨率走：1440p 的副屏缩到窗口里显示时，
        // 指针该和本机鼠标差不多大，而不是跟着缩放变小。
        let size = (rect.height() / 34.0).clamp(16.0, 64.0);
        // 位图只在形状变化时随报文发一次，后面的报文都是 `None`。以前这里
        // 直接整条覆盖，于是自定义主题光标在第二次移动时变回标准箭头，而且
        // 热点退回方框中心，偏出小半个指针身位（v0.8.1）。
        if let Some(image) = &cursor.image {
            self.last_image = Some(image.clone());
        }
        let image = cursor.image.clone().or_else(|| self.last_image.clone());
        let hot = self.hotspot(cursor, size, image.as_ref());
        let at = map_pointer(rect, cursor.x, cursor.y);
        let origin = at - hot.to_vec2();

        if self.last_rect != Some(rect) {
            self.last_rect = Some(rect);
            log::info!(
                "指针映射：画面 {:?}，归一化点 ({:.4}, {:.4}) → ({:.1}, {:.1})，尺寸 {:.1}",
                rect,
                cursor.x,
                cursor.y,
                at.x,
                at.y,
                size
            );
        }

        if let Some(shape) = cursor.shape.checked_sub(1) {
            if self.draw_vector(painter, origin, size, shape) {
                self.draw_edge_marker(painter, rect, cursor, size);
                return;
            }
        }
        if let Some(image) = image.as_ref() {
            if self.draw_bitmap(ctx, painter, origin, size, image) {
                self.draw_edge_marker(painter, rect, cursor, size);
                return;
            }
        }
        // 兜底：主机没给任何可识别的东西时，画标准箭头，总比没有指针好。
        self.draw_vector(painter, origin, size, 0);
        self.draw_edge_marker(painter, rect, cursor, size);
    }

    /// 主机烤帧模式下的跨屏提示（v0.8.2）。
    ///
    /// 默认模式里箭头是主机画进视频帧的，观看端不能再画一支，否则双箭头。
    /// 但指针跑到隔壁屏之后，这块屏的帧里**根本没有箭头** —— 用户看到的是
    /// "指针走到边上就消失了"。这时只补一个朝外的小三角，说清楚它去哪了；
    /// 不画箭头，避免指针回来时和帧里的那支重叠。
    pub fn draw_away_hint(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        cursor: &CursorUpdate,
    ) {
        if cursor.away == 0 || !cursor.visible || rect.width() < 4.0 {
            return;
        }
        let size = (rect.height() / 34.0).clamp(16.0, 64.0);
        self.draw_edge_marker(painter, rect, cursor, size);
    }

    /// 指针在隔壁屏时，在它越过去的那条边内侧画一个小三角，朝外。
    ///
    /// 箭头本身已经贴着边了（`map_pointer` 把越界坐标压到 0..1，和 Windows
    /// 在屏幕最后一列只露出箭头尖是一样的），所以这里不重复表达位置，只补一句
    /// "它没丢，在那边"——两路客户端各接一块屏时，这一句就是跨屏的全部可见证据
    /// （v0.8.0）。
    fn draw_edge_marker(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        cursor: &CursorUpdate,
        size: f32,
    ) {
        let dir = match cursor.away {
            1 => (-1.0, 0.0),
            2 => (1.0, 0.0),
            3 => (0.0, -1.0),
            4 => (0.0, 1.0),
            _ => return,
        };
        let at = map_pointer(rect, cursor.x, cursor.y);
        let d = (size * 0.5).clamp(6.0, 14.0);
        let (dx, dy) = dir;
        let push = |p: Pos2| {
            Pos2::new(
                (p.x + dx * d).clamp(rect.left() + 1.0, rect.right() - 1.0),
                (p.y + dy * d).clamp(rect.top() + 1.0, rect.bottom() - 1.0),
            )
        };
        // 三角形的尖朝画面外，底边留在画面内：贴在边上而不是压在边上。
        let tip = push(at);
        let base = Pos2::new(at.x - dx * d * 0.2, at.y - dy * d * 0.2);
        let arm = Pos2::new(base.x - dy * d * 0.55, base.y + dx * d * 0.55);
        let arm2 = Pos2::new(base.x + dy * d * 0.55, base.y - dx * d * 0.55);
        painter.add(Shape::convex_polygon(
            vec![tip, arm, arm2],
            BODY,
            Stroke::new(1.2, INK),
        ));
    }

    /// 指针热点（像素）。热点是箭头的尖、I 形的中心、手形的食指尖。
    fn hotspot(
        &self,
        cursor: &CursorUpdate,
        size: f32,
        image: Option<&crate::protocol::CursorImage>,
    ) -> Pos2 {
        if cursor.shape == 0 {
            if let Some(image) = image {
                // 位图按高度缩放到 size，热点要按同一比例缩放。
                let k = if image.height == 0 {
                    1.0
                } else {
                    size / image.height as f32
                };
                return Pos2::new(image.hot_x as f32 * k, image.hot_y as f32 * k);
            }
        }
        let k = size / BOX;
        let unit = hotspot_units(cursor.shape);
        Pos2::new(unit.x * k, unit.y * k)
    }

    fn draw_vector(&mut self, painter: &egui::Painter, origin: Pos2, size: f32, shape: u8) -> bool {
        let Some((prims, _unit_hot)) = prims(shape) else {
            return false;
        };
        let k = size / BOX;
        let map = |p: &Pos2| Pos2::new(origin.x + p.x * k, origin.y + p.y * k);

        for (slot, prim) in prims.into_iter().enumerate() {
            match prim {
                Prim::Solid(points, width) => {
                    let scaled: Vec<Pos2> = points.iter().map(map).collect();
                    let tris = self
                        .tris
                        .entry((shape, slot))
                        .or_insert_with(|| triangulate(&points));
                    if !tris.is_empty() {
                        let mut mesh = Mesh::default();
                        for p in &scaled {
                            mesh.colored_vertex(*p, BODY);
                        }
                        for [a, b, c] in tris.iter() {
                            mesh.add_triangle(*a, *b, *c);
                        }
                        painter.add(Shape::mesh(mesh));
                    }
                    painter.add(Shape::closed_line(
                        scaled,
                        Stroke::new((width * k).max(0.8), INK),
                    ));
                }
                Prim::Line(points, width) => {
                    let scaled: Vec<Pos2> = points.iter().map(map).collect();
                    let w = (width * k).max(0.8);
                    painter.add(Shape::line(scaled.clone(), Stroke::new(w + 1.6 * k, INK)));
                    painter.add(Shape::line(scaled, Stroke::new(w, BODY)));
                }
                Prim::Ink(points, width, color) => {
                    let scaled: Vec<Pos2> = points.iter().map(map).collect();
                    painter.add(Shape::line(scaled, Stroke::new((width * k).max(0.6), color)));
                }
                Prim::Ring(center, radius, width, color) => {
                    let c = map(&center);
                    let pts = circle(c, radius * k);
                    painter.add(Shape::closed_line(pts, Stroke::new(width * k, color)));
                }
                Prim::Text(text, at, px) => {
                    let p = map(&at);
                    painter.text(
                        p,
                        Align2::CENTER_CENTER,
                        text,
                        FontId::proportional(px * k),
                        INK,
                    );
                }
            }
        }
        true
    }

    /// 自定义主题光标是一条位图。只在内容变化时上传纹理，移动位置不重传。
    fn draw_bitmap(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        origin: Pos2,
        size: f32,
        image: &crate::protocol::CursorImage,
    ) -> bool {
        if image.width == 0 || image.height == 0 || image.rgba.len() < 4 {
            return false;
        }
        let key = fingerprint(image);
        let texture = match &self.bitmap {
            Some((k, handle)) if *k == key => handle.clone(),
            _ => {
                let pixels = to_color_image(image);
                let handle = ctx.load_texture(
                    "cursor_bitmap",
                    pixels,
                    egui::TextureOptions::NEAREST,
                );
                self.bitmap = Some((key, handle.clone()));
                handle
            }
        };
        // 位图按「高度对齐到 size」缩放。`origin` 已经扣掉了热点，这里直接
        // 从左上角铺开，不要再加一次偏移（否则指针会以热点为左上角）。
        let k = size / image.height as f32;
        let w = image.width as f32 * k;
        let h = image.height as f32 * k;
        let rect = Rect::from_min_size(origin, egui::vec2(w, h));
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        true
    }
}

/// 预乘 RGBA → egui 的 `ColorImage`。egui 要的是非预乘，除回去。
fn to_color_image(image: &crate::protocol::CursorImage) -> egui::ColorImage {
    let mut pixels = Vec::with_capacity(image.rgba.len() / 4);
    for px in image.rgba.chunks_exact(4) {
        let a = px[3];
        if a == 0 {
            pixels.push(Color32::TRANSPARENT);
            continue;
        }
        let unpremul = |v: u8| ((v as u32 * 255) / a as u32).min(255) as u8;
        pixels.push(Color32::from_rgba_unmultiplied(
            unpremul(px[0]),
            unpremul(px[1]),
            unpremul(px[2]),
            a,
        ));
    }
    egui::ColorImage::new([image.width as usize, image.height as usize], pixels)
}

fn fingerprint(image: &crate::protocol::CursorImage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    image.width.hash(&mut h);
    image.height.hash(&mut h);
    image.rgba.len().hash(&mut h);
    // 没必要整张哈希；取首尾各 64 字节足够区分形状。
    image.rgba[..image.rgba.len().min(64)].hash(&mut h);
    let tail = image.rgba.len().saturating_sub(64);
    image.rgba[tail..].hash(&mut h);
    h.finish()
}

fn circle(center: Pos2, radius: f32) -> Vec<Pos2> {
    (0..28)
        .map(|i| {
            let a = i as f32 / 28.0 * std::f32::consts::TAU;
            Pos2::new(center.x + radius * a.cos(), center.y + radius * a.sin())
        })
        .collect()
}

/// 热点的单位坐标，必须和 `prims` 里那套几何一致。
fn hotspot_units(shape: u8) -> Pos2 {
    match shape {
        // 主机没给形状编号（0）时画的是兜底箭头，热点必须跟着箭头的尖，
        // 否则整支箭头会以中心对齐，偏出小半个身位（v0.8.1）。
        0 | 1 => Pos2::new(3.0, 2.0), // 箭头：尖端
        2 => Pos2::new(16.0, 16.0),  // I 形：中心
        12 => Pos2::new(12.0, 9.5),  // 手形：食指指尖（与 hand() 的第一指顶点一致）
        13 | 14 => Pos2::new(3.0, 2.0), // 后台运行 / 帮助：箭头尖
        15 => Pos2::new(16.0, 27.5), // 定位针：针尖（针脚画到 y=27，笔画中心再加半个线宽）
        16 => Pos2::new(16.0, 9.0),  // 人形：头心
        5 => Pos2::new(16.0, 2.5),   // 上箭头：尖
        _ => Pos2::new(16.0, 16.0),
    }
}

/// 标准光标几何。0..=15 对应主机 `CursorShape` 的 1..=16。
fn prims(shape: u8) -> Option<(Vec<Prim>, Pos2)> {
    let p = |x: f32, y: f32| Pos2::new(x, y);
    let arrow = |s: f32, dx: f32, dy: f32| -> Vec<Pos2> {
        vec![
            p(3.0 * s + dx, 2.0 * s + dy),
            p(3.0 * s + dx, 26.0 * s + dy),
            p(8.8 * s + dx, 19.8 * s + dy),
            p(12.4 * s + dx, 28.0 * s + dy),
            p(16.2 * s + dx, 26.3 * s + dy),
            p(12.6 * s + dx, 18.2 * s + dy),
            p(18.8 * s + dx, 18.2 * s + dy),
        ]
    };
    // 水平双向箭头；对角线用它旋转得到。
    let double_arrow = || -> Vec<Pos2> {
        vec![
            p(2.5, 16.0), p(9.0, 10.5), p(9.0, 13.6), p(23.0, 13.6), p(23.0, 10.5),
            p(29.5, 16.0), p(23.0, 21.5), p(23.0, 18.4), p(9.0, 18.4), p(9.0, 21.5),
        ]
    };
    let rotate = |pts: &[Pos2], deg: f32| -> Vec<Pos2> {
        let r = deg.to_radians();
        let (s, c) = (r.sin(), r.cos());
        pts.iter()
            .map(|q| {
                let (x, y) = (q.x - 16.0, q.y - 16.0);
                p(16.0 + x * c - y * s, 16.0 + x * s + y * c)
            })
            .collect()
    };

    let prims = match shape {
        0 => vec![Prim::Solid(arrow(1.0, 0.0, 0.0), 1.6)], // 箭头
        1 => vec![
            // I 形：一竖两横加四个小竖头。两端必须是平的，圆头会把四个
            // serif 画成圆点，整支看起来像哑铃。
            Prim::Line(vec![p(11.8, 7.0), p(20.2, 7.0)], 2.0),
            Prim::Line(vec![p(16.0, 7.0), p(16.0, 25.0)], 2.0),
            Prim::Line(vec![p(11.8, 25.0), p(20.2, 25.0)], 2.0),
            Prim::Line(vec![p(11.8, 7.0), p(11.8, 9.6)], 2.0),
            Prim::Line(vec![p(20.2, 7.0), p(20.2, 9.6)], 2.0),
            Prim::Line(vec![p(11.8, 25.0), p(11.8, 22.4)], 2.0),
            Prim::Line(vec![p(20.2, 25.0), p(20.2, 22.4)], 2.0),
        ],
        2 => vec![
            // 沙漏：上下两个三角对顶，加上下两条横沿。
            Prim::Solid(vec![p(10.0, 5.0), p(22.0, 5.0), p(16.0, 16.0)], 1.4),
            Prim::Solid(vec![p(10.0, 27.0), p(22.0, 27.0), p(16.0, 16.0)], 1.4),
            Prim::Ink(vec![p(9.0, 5.0), p(23.0, 5.0)], 1.5, INK),
            Prim::Ink(vec![p(9.0, 27.0), p(23.0, 27.0)], 1.5, INK),
        ],
        3 => vec![
            Prim::Line(vec![p(16.0, 4.0), p(16.0, 28.0)], 2.2),
            Prim::Line(vec![p(4.0, 16.0), p(28.0, 16.0)], 2.2),
        ], // 十字
        4 => vec![Prim::Solid(
            vec![
                p(16.0, 2.5), p(9.5, 10.0), p(13.4, 10.0), p(13.4, 28.0),
                p(18.6, 28.0), p(18.6, 10.0), p(22.5, 10.0),
            ],
            1.5,
        )], // 上箭头
        5 => vec![Prim::Solid(rotate(&double_arrow(), 45.0), 1.4)],  // 西北-东南
        6 => vec![Prim::Solid(rotate(&double_arrow(), -45.0), 1.4)], // 东北-西南
        7 => vec![Prim::Solid(double_arrow(), 1.4)],                 // 左右
        8 => vec![Prim::Solid(rotate(&double_arrow(), 90.0), 1.4)],  // 上下
        9 => vec![
            // 四向箭头：四个三角各自填充，中间用两条深色线连起来。
            // 十二个点串成一条轮廓会自交，ear-clipping 会直接放弃填充。
            Prim::Solid(vec![p(16.0, 2.0), p(11.2, 8.0), p(20.8, 8.0)], 1.3),
            Prim::Solid(vec![p(16.0, 30.0), p(11.2, 24.0), p(20.8, 24.0)], 1.3),
            Prim::Solid(vec![p(2.0, 16.0), p(8.0, 11.2), p(8.0, 20.8)], 1.3),
            Prim::Solid(vec![p(30.0, 16.0), p(24.0, 11.2), p(24.0, 20.8)], 1.3),
            Prim::Ink(vec![p(16.0, 7.0), p(16.0, 25.0)], 1.4, INK),
            Prim::Ink(vec![p(7.0, 16.0), p(25.0, 16.0)], 1.4, INK),
        ], // 全向移动（四箭头）
        10 => vec![
            // 禁止：红环 + 红杠。不能用 Prim::Line，那条是白心带黑边。
            Prim::Ring(p(16.0, 16.0), 11.0, 3.4, RED),
            Prim::Ink(vec![p(8.4, 8.4), p(23.6, 23.6)], 3.4, RED),
        ],
        11 => vec![Prim::Solid(hand(), 1.4)], // 手形
        12 => vec![
            // 后台运行：缩小并偏移的箭头 + 两枚对顶三角（沙漏）。
            Prim::Solid(arrow(0.82, 0.5, 0.5), 1.5),
            Prim::Solid(vec![p(21.0, 17.0), p(29.0, 17.0), p(25.0, 24.0)], 1.2),
            Prim::Solid(vec![p(21.0, 31.0), p(29.0, 31.0), p(25.0, 24.0)], 1.2),
        ],
        13 => vec![
            Prim::Solid(arrow(0.82, 0.5, 0.5), 1.5),
            Prim::Text("?", p(25.0, 30.0), 13.0),
        ], // 帮助
        14 => vec![
            Prim::Solid(
                vec![
                    p(12.0, 6.0), p(20.0, 6.0), p(18.5, 13.0),
                    p(22.0, 16.0), p(10.0, 16.0), p(13.5, 13.0),
                ],
                1.3,
            ),
            Prim::Ink(vec![p(16.0, 16.0), p(16.0, 27.0)], 1.8, INK),
        ], // 定位针
        15 => vec![
            Prim::Solid(circle(p(16.0, 9.0), 4.6), 1.3),
            Prim::Solid(body(), 1.3),
        ], // 人形
        _ => return None,
    };
    Some((prims, hotspot_units(shape + 1)))
}

/// 手形：掌心 + 四指 + 拇指。
///
/// 安卓端是把一条带圆弧的 Path 交给 Canvas 填充；这里换成一条**不自交**的
/// 折线轮廓，因为填充走的是 ear-clipping，它要求简单多边形。视觉上两者是
/// 同一只手：四根手指高低不同，拇指在左下伸出。
fn hand() -> Vec<Pos2> {
    let p = |x: f32, y: f32| Pos2::new(x, y);
    vec![
        p(12.0, 22.0),
        p(12.0, 9.5),
        p(14.2, 9.5),
        p(14.2, 8.5),
        p(16.4, 8.5),
        p(16.4, 10.2),
        p(18.6, 10.2),
        p(18.6, 13.0),
        p(20.8, 13.0),
        p(20.8, 21.0),
        p(18.0, 26.2),
        p(13.6, 28.0),
        p(10.4, 28.0),
        p(7.0, 26.2),
        p(4.6, 22.8),
        p(3.2, 20.6),
        p(5.4, 19.6),
        p(8.0, 22.4),
        p(9.6, 21.0),
    ]
}

/// 人形身体：肩到腰的一段对称曲线（贝塞尔采样成折线）。
fn body() -> Vec<Pos2> {
    let mut out = Vec::new();
    let start = Pos2::new(6.0, 28.0);
    let c1 = Pos2::new(6.0, 20.0);
    let c2 = Pos2::new(11.0, 16.5);
    let mid = Pos2::new(16.0, 16.5);
    let c3 = Pos2::new(21.0, 16.5);
    let c4 = Pos2::new(26.0, 20.0);
    let end = Pos2::new(26.0, 28.0);
    out.push(start);
    cubic(start, c1, c2, mid, &mut out);
    cubic(mid, c3, c4, end, &mut out);
    out
}

fn cubic(p0: Pos2, c1: Pos2, c2: Pos2, p1: Pos2, out: &mut Vec<Pos2>) {
    const STEPS: usize = 8;
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.x + 3.0 * u * u * t * c1.x + 3.0 * u * t * t * c2.x + t * t * t * p1.x;
        let y = u * u * u * p0.y + 3.0 * u * u * t * c1.y + 3.0 * u * t * t * c2.y + t * t * t * p1.y;
        out.push(Pos2::new(x, y));
    }
}

/// Ear clipping：把简单多边形拆成三角形。
///
/// 用 f64 计算，不用 `Pos2` 的 f32：45° 旋转出来的对角线形状里有大量接近
/// 共线的顶点，f32 的误差会让「这个顶点在不在三角形里」判反，于是裁出重叠
/// 的三角形 —— 表现就是填充面积比多边形还大一块。f64 下这些判断是稳定的。
///
/// 剩下的顶点如果全都共线（双向箭头中间那条竖边就是这样），面积为 0，
/// 不可能也不需要再拆，直接收工。
fn triangulate(points: &[Pos2]) -> Vec<[u32; 3]> {
    let n = points.len();
    if n < 3 {
        return Vec::new();
    }
    let p: Vec<(f64, f64)> = points.iter().map(|q| (q.x as f64, q.y as f64)).collect();
    // 坐标量级 32，叉积量级 1e3；1e-9 足够严格，又不会把 f32→f64 的
    // 表示误差当成共线。
    const EPS: f64 = 1e-9;

    let area2: f64 = (0..n)
        .map(|i| {
            let a = p[i];
            let b = p[(i + 1) % n];
            a.0 * b.1 - b.0 * a.1
        })
        .sum();
    let mut idx: Vec<usize> = (0..n).collect();
    // 统一成逆时针，凸性判断才有固定符号。
    if area2 < 0.0 {
        idx.reverse();
    }

    let mut out = Vec::with_capacity(n.saturating_sub(2));
    let mut guard = 0usize;
    while idx.len() > 3 && guard < n * n * 4 {
        guard += 1;
        let m = idx.len();
        let mut clipped = false;
        for i in 0..m {
            let a = idx[(i + m - 1) % m];
            let b = idx[i];
            let c = idx[(i + 1) % m];
            // 逆时针多边形里，凸顶点的叉积为正。共线（≈0）不算凸。
            if crossf(p[a], p[b], p[c]) <= EPS {
                continue;
            }
            let mut blocked = false;
            for &j in &idx {
                if j == a || j == b || j == c {
                    continue;
                }
                if inside(p[j], p[a], p[b], p[c], EPS) {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                continue;
            }
            out.push([a as u32, b as u32, c as u32]);
            idx.remove(i);
            clipped = true;
            break;
        }
        if !clipped {
            break;
        }
    }
    if idx.len() == 3 {
        let (a, b, c) = (idx[0], idx[1], idx[2]);
        if crossf(p[a], p[b], p[c]).abs() > EPS {
            out.push([a as u32, b as u32, c as u32]);
        }
    }
    out
}

fn crossf(o: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

/// 点是否落在逆时针三角形 abc 内**或边界上**。边界也算，否则共线的相邻
/// 顶点会被漏掉，导致一个本不该用的 ear 被裁下来。
fn inside(q: (f64, f64), a: (f64, f64), b: (f64, f64), c: (f64, f64), eps: f64) -> bool {
    let d1 = crossf(a, b, q);
    let d2 = crossf(b, c, q);
    let d3 = crossf(c, a, q);
    d1 >= -eps && d2 >= -eps && d3 >= -eps
}




#[cfg(test)]
mod tests {
    use super::*;

    /// 多边形面积（鞋带公式），只给测试对比三角形拆分的总面积用。
    ///
    /// 以前这里调 `signed_area`，那个函数已经不在生产代码里了，测试因此
    /// 一直编译不过（v0.7.5 顺手补上）。
    fn poly_area(pts: &[Pos2]) -> f32 {
        let n = pts.len();
        let mut sum = 0.0;
        for i in 0..n {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            sum += a.x * b.y - b.x * a.y;
        }
        (sum * 0.5).abs()
    }

    fn mesh_area(pts: &[Pos2], tris: &[[u32; 3]]) -> f32 {
        tris.iter()
            .map(|[a, b, c]| {
                let (pa, pb, pc) = (pts[*a as usize], pts[*b as usize], pts[*c as usize]);
                ((pb.x - pa.x) * (pc.y - pa.y) - (pc.x - pa.x) * (pb.y - pa.y)).abs() * 0.5
            })
            .sum()
    }

    /// 每个实心块都必须能三角化，而且三角形面积之和要等于多边形面积。
    ///
    /// 面积守恒是三角化正确的充要判据：少一块、重叠一块、翻转一块都会立刻
    /// 反映成偏差。自交多边形（ear-clipping 会直接放弃）也会在这里暴露成
    /// 「一个三角形都没有」。
    #[test]
    fn every_solid_shape_triangulates() {
        // I 形、十字、禁止是纯线条形状，本来就没有实心块，所以只统计总量。
        let mut total_solids = 0;
        for shape in 0..16u8 {
            let (prims, _) = prims(shape).unwrap_or_else(|| panic!("shape {shape} missing"));
            let mut solids = 0;
            for (slot, prim) in prims.into_iter().enumerate() {
                let Prim::Solid(points, _) = prim else { continue };
                solids += 1;
                let tris = triangulate(&points);
                assert!(
                    !tris.is_empty(),
                    "shape {shape} slot {slot}: 三角化失败（{} 个点，可能自交）",
                    points.len()
                );
                let want = poly_area(&points);
                let got = mesh_area(&points, &tris);
                assert!(
                    (want - got).abs() <= want.max(0.01) * 0.02,
                    "shape {shape} slot {slot}: 面积 {want:.3} vs 三角形 {got:.3}"
                );
            }
            total_solids += solids;
            assert!(solids > 0 || matches!(shape, 1 | 3 | 10), "shape {shape} 没有实心块");
        }
        assert!(total_solids >= 20, "实心块太少，形状表可能漏了内容");
    }

    /// 全部 16 种形状都要有几何，编号 1..=16 之外返回 None。
    #[test]
    fn shape_table_is_complete() {
        for shape in 0..16u8 {
            assert!(prims(shape).is_some(), "shape {shape} 缺失");
        }
        assert!(prims(16).is_none(), "越界编号应返回 None");
    }

    /// 热点必须落在方框内（0..32），否则箭头会画在鼠标点的旁边。
    #[test]
    fn hotspots_are_inside_the_box() {
        for shape in 1..=16u8 {
            let h = hotspot_units(shape);
            assert!(
                (0.0..=BOX).contains(&h.x) && (0.0..=BOX).contains(&h.y),
                "shape {shape} 热点 ({}, {}) 超出方框",
                h.x,
                h.y
            );
        }
    }

    /// 热点必须落在形状真实的尖端上，不然「箭头的尖」和「鼠标的点」不是同一点，
    /// 表现就是一个很难和延迟区分的固定偏移。
    #[test]
    fn hotspots_match_geometry() {
        // 箭头：第一个顶点就是尖。
        let (arrow_parts, hot) = prims(0).expect("arrow");
        let Prim::Solid(points, _) = &arrow_parts[0] else {
            panic!("箭头不是实心形状")
        };
        assert!(
            (points[0] - hot).length() < 0.01,
            "箭头热点 {hot:?} 不在尖 {:?} 上",
            points[0]
        );

        // 定位针（协议 15 → 表里 14）：针脚画到 y=27，笔画中心再加半个线宽。
        let (pin_parts, hot) = prims(14).expect("pin");
        let Prim::Ink(needle, width, _) = &pin_parts[1] else {
            panic!("定位针没有针脚")
        };
        let tip = *needle.last().unwrap() + egui::vec2(0.0, width * 0.5);
        assert!(
            (tip - hot).length() < 1.0,
            "定位针热点 {hot:?} 离针尖 {tip:?} 太远"
        );
    }

    /// 归一化坐标必须映到**画面**上，不是面板上。
    ///
    /// v0.4.5 的偏移 bug 就是按面板换算的：面板 1200x800、画面 1200x637.8，
    /// 底部差 81 点，而且越往下越大 —— 看起来像"网络延迟"其实是几何错了。
    #[test]
    fn pointer_maps_inside_the_picture_not_the_panel() {
        let panel = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let rect = fit_rect(panel, egui::vec2(2542.0, 1351.0));

        // 等比：宽占满，高度按比例。
        assert!((rect.width() - 1200.0).abs() < 0.01);
        assert!((rect.height() - 637.8).abs() < 1.0);
        // 居中：上下各留一条黑边。
        assert!((rect.top() - (800.0 - rect.height()) / 2.0).abs() < 0.01);

        // 画面底边 = 归一化 y=1.0，而不是面板底边。
        let bottom = map_pointer(rect, 0.5, 1.0);
        assert!((bottom.y - rect.bottom()).abs() < 0.01);
        assert!(
            (bottom.y - panel.bottom()).abs() > 50.0,
            "又按面板高度换算了（这就是 v0.4.5 的 bug）"
        );
        // 四角 + 中心。
        let tl = map_pointer(rect, 0.0, 0.0);
        assert!((tl - rect.left_top()).length() < 0.01);
        let br = map_pointer(rect, 1.0, 1.0);
        assert!((br - rect.right_bottom()).length() < 0.01);
        let mid = map_pointer(rect, 0.5, 0.5);
        assert!((mid - rect.center()).length() < 0.01);
        // 面板比画面更"竖"时（pillarbox），横向也不能溢出。
        let wide = Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 700.0));
        let r2 = fit_rect(wide, egui::vec2(2542.0, 1351.0));
        assert!(r2.right() <= wide.right() + 0.01 && r2.left() >= wide.left() - 0.01);
    }

    /// 观看端屏幕比主机画面大时必须等比放大铺满（v0.8.5）。
    ///
    /// 2K 观看端全屏连 1K 主机：以前的 `.min(1.0)` 把画面锁在 1920x1080，
    /// 画在 2560x1440 正中留一圈黑边，看起来像「全屏铺不满」。
    #[test]
    fn small_native_upscales_to_fill_large_viewport() {
        let area = Rect::from_min_size(Pos2::ZERO, egui::vec2(2560.0, 1440.0));
        let rect = fit_rect(area, egui::vec2(1920.0, 1080.0));

        // 等比放大到宽、高都刚好占满，不溢出、不留边。
        assert!(
            (rect.width() - area.width()).abs() < 0.01
                && (rect.height() - area.height()).abs() < 0.01,
            "1K 画面没有放大铺满 2K 窗口：{rect:?}"
        );
        assert!((rect.left() - area.left()).abs() < 0.01);
        assert!((rect.top() - area.top()).abs() < 0.01);

        // 指针映射用的就是同一个放大后的矩形：画面铺满了，点击也要对得上。
        let corner = map_pointer(rect, 1.0, 1.0);
        assert!((corner - area.right_bottom()).length() < 0.01);

        // 宽高比不一致时只按较短的边放大，保持比例不拉伸（留细边但不变形）。
        let tall_area = Rect::from_min_size(Pos2::ZERO, egui::vec2(1440.0, 2560.0));
        let tall_rect = fit_rect(tall_area, egui::vec2(1920.0, 1080.0));
        assert!((tall_rect.width() - 1440.0).abs() < 0.01);
        assert!((tall_rect.height() - 810.0).abs() < 0.01, "画面被拉伸变形了");
    }

    /// 画面「画出来的矩形」必须等于「指针映射用的矩形」。
    ///
    /// 这是偏移 bug 的端到端回归：把纹理真画一遍，取三角化后网格的包围盒，
    /// 和映射矩形逐边比较。只要以后有人把画面改回 `ui.add(Image)` 并继续
    /// 用 `Response::rect`，这个测试就会红。
    #[test]
    fn painted_rect_equals_mapping_rect() {
        let ctx = egui::Context::default();
        let tex = ctx.load_texture(
            "video",
            egui::ColorImage::filled([640, 340], Color32::from_rgb(1, 2, 3)),
            egui::TextureOptions::NEAREST,
        );
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 700.0));
        let mut mapped = Rect::NOTHING;

        let out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui_root| {
                mapped = egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(Color32::BLACK))
                    .show(ui_root, |ui| {
                        let rect = fit_rect(ui.max_rect(), tex.size_vec2());
                        ui.painter().image(
                            tex.id(),
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                        rect
                    })
                    .inner;
            },
        );

        let painted = out
            .shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                Shape::Mesh(m) => {
                    let mut r = Rect::NOTHING;
                    for v in &m.vertices {
                        r.extend_with(v.pos);
                    }
                    Some(r)
                }
                _ => None,
            })
            .fold(Rect::NOTHING, |a, b| a.union(b));

        assert!(painted.is_finite(), "这一帧没有画出纹理网格");
        assert!(
            (painted.left() - mapped.left()).abs() < 1.0
                && (painted.top() - mapped.top()).abs() < 1.0
                && (painted.width() - mapped.width()).abs() < 1.0
                && (painted.height() - mapped.height()).abs() < 1.0,
            "映射矩形 {mapped:?} 与绘制矩形 {painted:?} 不重合"
        );
    }
}

/// 把每个形状的填充三角形和描边 dump 成文本，交给外部脚本渲染成图。
///
/// 这是唯一能确认「画出来长什么样」的手段：`cargo test` 只能证明数值上
/// 面积守恒，证明不了箭头看起来像不像 Windows 的那一支。仓库里没有图像
/// 依赖，所以只写坐标，由 Python 侧光栅化。
#[cfg(test)]
mod dump {
    use super::*;

    #[test]
    fn write_preview_data() {
        use std::fmt::Write as _;
        let mut s = String::new();
        for shape in 0..16u8 {
            let (prims, hot) = prims(shape).expect("shape");
            let _ = writeln!(s, "SHAPE {shape} {:.3} {:.3}", hot.x, hot.y);
            for prim in prims {
                match prim {
                    Prim::Solid(points, w) => {
                        let tris = triangulate(&points);
                        let _ = writeln!(s, "SOLID {w} {}", points.len());
                        for p in &points {
                            let _ = writeln!(s, "{:.4} {:.4}", p.x, p.y);
                        }
                        let _ = writeln!(s, "TRIS {}", tris.len());
                        for t in &tris {
                            let _ = writeln!(s, "{} {} {}", t[0], t[1], t[2]);
                        }
                    }
                    Prim::Line(points, w) => {
                        let _ = writeln!(s, "LINE {w} {}", points.len());
                        for p in &points {
                            let _ = writeln!(s, "{:.4} {:.4}", p.x, p.y);
                        }
                    }
                    Prim::Ink(points, w, c) => {
                        let _ = writeln!(
                            s,
                            "INK {w} {:.3} {:.3} {:.3} {}",
                            c.r() as f32 / 255.0,
                            c.g() as f32 / 255.0,
                            c.b() as f32 / 255.0,
                            points.len()
                        );
                        for p in &points {
                            let _ = writeln!(s, "{:.4} {:.4}", p.x, p.y);
                        }
                    }
                    Prim::Ring(c, r, w, col) => {
                        let _ = writeln!(
                            s,
                            "RING {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3}",
                            c.x,
                            c.y,
                            r,
                            w,
                            col.r() as f32 / 255.0,
                            col.g() as f32 / 255.0,
                            col.b() as f32 / 255.0
                        );
                    }
                    Prim::Text(t, at, px) => {
                        let _ = writeln!(s, "TEXT {:.3} {:.3} {px} {t}", at.x, at.y);
                    }
                }
            }
        }
        let path = std::env::temp_dir().join("extendo_cursor_preview.txt");
        std::fs::write(&path, s).expect("write preview data");
        eprintln!("preview data: {}", path.display());
    }
}
