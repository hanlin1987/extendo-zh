//! Stub mirroring `host/src/backend/mod.rs` types that protocol.rs references.

#[derive(Clone, Debug)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CursorUpdate {
    pub x: f32,
    pub y: f32,
    pub visible: bool,
    pub source_width: u32,
    pub image: Option<CursorImage>,
}
