//! 「最近连接」：一台电脑一条，按主机的 TLS 证书指纹归并（v0.6.2）。
//!
//! 和安卓端 v0.5.3 / v0.5.4 同一套规则：
//!
//! * 身份是证书指纹，不是「用户敲进去的那串字」。同一个域名连一次、再用它
//!   当前的 IPv4 连一次，得到的是同一条记录，不会分裂成两条。
//! * 一条记录里存三档入口：IPv4、IPv6、域名。IPv4 的包里装不下 IPv6 字面量，
//!   字面量里也装不下域名，所以「从没用过的那一族」只能由主机自己上报
//!   （`MSG_HOST_ADDRS`），或者靠域名解析补上。
//! * 尝试顺序：上次成功的那条排头，其余按 IPv4 → IPv6 → 域名；最近失败过的
//!   同类入口往后压。局域网和外网都只等一次，不会每次固定空转。
//!
//! 存 `%APPDATA%/extendo-viewer/hosts_v2.json`；旧的 `recent.json` 在第一次
//! 加载时迁进来，原文件保留（想回退到 0.6.1 也不丢东西）。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::protocol::{ADDR_V4, ADDR_V6, DEFAULT_PORT};

/// 地址的来路。声明顺序就是兜底时的尝试顺序：v4 → v6 → 域名。
/// `Txt`（v0.6.5 已移除该功能）只为旧记录 JSON 能反序列化而保留，
/// 不再生成、不再拨号，加载时直接过滤掉。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AddressKind {
    Ipv4,
    Ipv6,
    Name,
    /// 仅兼容旧记录：v0.6.0~0.6.4 的 `txt://域名` 入口。加载时过滤。
    Txt,
}

impl AddressKind {
    /// 按字面量判断是哪一档。`[2001:db8::1]` 这种带括号的也算 IPv6。
    /// txt:// 已废弃（v0.6.5）：不再产出，按域名处理（反正是无效地址，
    /// 加载时会被过滤掉）。
    pub fn of(value: &str) -> Self {
        let v = value.trim().trim_start_matches('[').trim_end_matches(']');
        match v.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => Self::Ipv4,
            Ok(std::net::IpAddr::V6(_)) => Self::Ipv6,
            Err(_) => Self::Name,
        }
    }

    /// 主机上报的 family 字节（`ADDR_V4` / `ADDR_V6`）。
    pub fn from_family(family: u8) -> Option<Self> {
        match family {
            ADDR_V4 => Some(Self::Ipv4),
            ADDR_V6 => Some(Self::Ipv6),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ipv4 => "IPv4",
            Self::Ipv6 => "IPv6",
            Self::Name => "域名",
            Self::Txt => "TXT",
        }
    }
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// 一条入口。`last_ok` / `last_fail` 是毫秒时间戳，只用来排序。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostAddress {
    pub kind: AddressKind,
    pub value: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default, rename = "lastOk")]
    pub last_ok: u64,
    #[serde(default, rename = "lastFail")]
    pub last_fail: u64,
}

impl HostAddress {
    pub fn new(kind: AddressKind, value: impl Into<String>, port: u16) -> Self {
        Self {
            kind,
            value: value.into(),
            port: if port == 0 { DEFAULT_PORT } else { port },
            last_ok: 0,
            last_fail: 0,
        }
    }

    pub fn from_text(value: &str, port: u16) -> Self {
        let value = value.trim().trim_matches(|c| c == '[' || c == ']');
        Self::new(AddressKind::of(value), value, port)
    }

    /// 列表里那一行：IPv6 加方括号，非默认端口带上端口。
    pub fn shown(&self) -> String {
        let host = if self.kind == AddressKind::Ipv6 {
            format!("[{}]", self.value)
        } else {
            self.value.clone()
        };
        if self.port == DEFAULT_PORT {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    fn same_as(&self, other: &HostAddress) -> bool {
        self.kind == other.kind
            && self.value.eq_ignore_ascii_case(&other.value)
            && self.port == other.port
    }
}

/// 一台电脑。`key` 是证书指纹（十六进制），连过一次之前为空。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedHost {
    #[serde(default)]
    pub key: String,
    /// 用户自己改的名字，优先显示。
    #[serde(default)]
    pub name: String,
    /// 主机自报的电脑名（`MSG_HOST_ADDRS` 里带的那个）。
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub addresses: Vec<HostAddress>,
    #[serde(default, rename = "usedAt")]
    pub used_at: u64,
}

impl SavedHost {
    /// 列表里用来定位这一行的键：有指纹就用指纹，没有就用首个入口。
    pub fn id(&self) -> String {
        if !self.key.is_empty() {
            format!("fp:{}", self.key)
        } else {
            format!(
                "tmp:{}",
                self.addresses.first().map(|a| a.value.clone()).unwrap_or_default()
            )
        }
    }

    /// 标题：改过的名字 → 主机自报的电脑名 → 首个入口。
    pub fn title(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        if !self.model.trim().is_empty() {
            return self.model.trim().to_string();
        }
        self.addresses
            .first()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| "未命名".to_string())
    }

    /// 按什么顺序试。规则见文件头。
    pub fn attempt_order(&self) -> Vec<HostAddress> {
        let mut worked: Vec<HostAddress> = self
            .addresses
            .iter()
            .filter(|a| a.last_ok > 0 && !a.value.trim().is_empty())
            .cloned()
            .collect();
        // 上次成功的排最前，最近成功的更前。
        worked.sort_by(|a, b| b.last_ok.cmp(&a.last_ok));

        let mut rest: Vec<HostAddress> = self
            .addresses
            .iter()
            .filter(|a| a.last_ok == 0 && !a.value.trim().is_empty())
            .cloned()
            .collect();
        rest.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                // 没失败过的同类入口排前面；都失败过就让最近失败的那条压后。
                .then((a.last_fail > 0).cmp(&(b.last_fail > 0)))
                .then(b.last_fail.cmp(&a.last_fail))
                .then_with(|| a.value.cmp(&b.value))
        });

        worked.extend(rest);
        worked
    }

    /// 副标题：三档入口按尝试顺序排一行。
    pub fn address_line(&self) -> String {
        let order = self.attempt_order();
        if order.is_empty() {
            return String::new();
        }
        let shown: Vec<String> = order.iter().take(3).map(HostAddress::shown).collect();
        let mut line = shown.join("  ·  ");
        if order.len() > 3 {
            line.push_str("  …");
        }
        line
    }

    fn owns(&self, value: &str, port: u16) -> bool {
        self.addresses
            .iter()
            .any(|a| a.value.eq_ignore_ascii_case(value.trim()) && a.port == port)
    }
}

/// 指纹转小写十六进制，作为存储键。
pub fn fingerprint_hex(fp: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in fp {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("extendo-viewer"))
}

/// 所有记住的电脑。加载时顺手做一次旧格式迁移。
#[derive(Debug, Default)]
pub struct HostBook {
    pub hosts: Vec<SavedHost>,
}

impl HostBook {
    pub fn load() -> Self {
        let Some(dir) = config_dir() else { return Self::default() };
        let path = dir.join("hosts_v2.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(mut hosts) = serde_json::from_str::<Vec<SavedHost>>(&text) {
            // v0.6.5 移除了 txt:// 功能：旧记录里的 TXT 入口直接丢弃。
            for h in &mut hosts {
                h.addresses.retain(|a| a.kind != AddressKind::Txt);
            }
            return Self { hosts };
        }
        }
        // 第一次跑 0.6.2：把 0.6.1 的 recent.json 迁过来。
        let mut book = Self::default();
        let legacy = dir.join("recent.json");
        if let Ok(text) = std::fs::read_to_string(&legacy) {
            if let Ok(list) = serde_json::from_str::<Vec<LegacyRecent>>(&text) {
                for e in list {
                    let mut host = SavedHost {
                        key: String::new(),
                        name: String::new(),
                        model: String::new(),
                        addresses: vec![HostAddress::from_text(&e.address, e.port)],
                        used_at: 0,
                    };
                    // 旧记录里那个「上次解析到的 IP」正好是另一族的入口。
                    let ip = e.ip.trim().to_string();
                    if !ip.is_empty() {
                        let extra = HostAddress::from_text(&ip, e.port);
                        if !host.addresses.iter().any(|a| a.same_as(&extra)) {
                            host.addresses.push(extra);
                        }
                    }
                    book.hosts.push(host);
                }
            }
        }
        if !book.hosts.is_empty() {
            book.save();
        }
        book
    }

    pub fn save(&self) {
        let Some(dir) = config_dir() else { return };
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.hosts) {
            let _ = std::fs::write(dir.join("hosts_v2.json"), text);
        }
    }

    /// 列表用：最近用过的排前面。
    pub fn rows(&self) -> Vec<SavedHost> {
        let mut list = self.hosts.clone();
        list.sort_by(|a, b| b.used_at.cmp(&a.used_at));
        list.truncate(10);
        list
    }

    pub fn get(&self, id: &str) -> Option<&SavedHost> {
        self.hosts.iter().find(|h| h.id() == id)
    }

    /// 点「最近连接」时用的顺序：跨记录找出所有认得这个地址的入口。
    ///
    /// 同一个 IP 可能同时属于两条记录（比如重装过主机、指纹换了），那就把
    /// 两边的入口并在一起，仍然按「成功的先试」排。
    pub fn order_for(&self, value: &str, port: u16) -> Vec<HostAddress> {
        let port = if port == 0 { DEFAULT_PORT } else { port };
        let needle = value.trim();
        // 这串地址属于哪一台，就按那一台的完整顺序试：上次成功的排头，
        // 然后是 v4 → v6 → 域名。只认地址本身（端口可能被换过）。
        let owner = self
            .hosts
            .iter()
            .find(|h| h.addresses.iter().any(|a| a.value.eq_ignore_ascii_case(needle)));
        let mut out = match owner {
            Some(host) => host.attempt_order(),
            // 没有任何记录认领它：这一串就是唯一入口。
            None => vec![HostAddress::from_text(value, port)],
        };
        // 用户点的这条入口，端口以这次为准（同一台机器换端口也是常见事）。
        for a in &mut out {
            if a.value.eq_ignore_ascii_case(needle) {
                a.port = port;
            }
        }
        out
    }

    /// 点下去的那一瞬间就建一条临时记录（还没有指纹），连上之后再认领。
    pub fn note_attempt(&mut self, value: &str, port: u16) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let port = if port == 0 { DEFAULT_PORT } else { port };
        if self.hosts.iter().any(|h| h.owns(value, port)) {
            // 已经有主：只把它挪到最前，别多建一条。
            if let Some(h) = self.hosts.iter_mut().find(|h| h.owns(value, port)) {
                h.used_at = now_ms();
            }
            self.save();
            return;
        }
        self.hosts.push(SavedHost {
            key: String::new(),
            name: String::new(),
            model: String::new(),
            addresses: vec![HostAddress::from_text(value, port)],
            used_at: now_ms(),
        });
        self.save();
    }

    /// 连上了：按指纹认领临时记录、并上同一台机器的其它入口。
    ///
    /// `resolved` 是这次域名解析出来的所有地址（v4 和 v6 都在里面），写进槽位
    /// 之后，下次就算当前这条入口失效，也有另一族可以兜底。
    pub fn remember_connected(
        &mut self,
        fingerprint: &str,
        model: &str,
        value: &str,
        port: u16,
        reached: &str,
        resolved: &[String],
    ) {
        if fingerprint.is_empty() {
            return;
        }
        let port = if port == 0 { DEFAULT_PORT } else { port };
        let now = now_ms();
        let reached = reached.trim();
        let value = value.trim();

        // 1) 已经认识这个指纹 → 就它；否则建一条新的（等下把临时的并进来）。
        let mut entry = match self
            .hosts
            .iter()
            .position(|h| h.key.eq_ignore_ascii_case(fingerprint))
        {
            Some(i) => self.hosts.remove(i),
            None => SavedHost {
                key: fingerprint.to_string(),
                name: String::new(),
                model: String::new(),
                addresses: Vec::new(),
                used_at: now,
            },
        };

        if !model.trim().is_empty() {
            entry.model = model.trim().to_string();
        }
        entry.used_at = now;

        // 2) 这次实际到达的入口记为成功；其余同类、从没成功过的清掉，
        //    免得「上次用的那个 IPv4」永远排在前面却已经不通了。
        let arrived = if reached.is_empty() { value } else { reached };
        let mut addr = HostAddress::from_text(arrived, port);
        addr.last_ok = now;
        entry.addresses.retain(|a| !a.same_as(&addr));
        entry.addresses.push(addr);

        // 3) 域名解析出来的两族地址都写进槽位（前缀变了也能自愈）。
        for ip in resolved {
            let ip = ip.trim();
            if ip.is_empty() || ip.contains('%') {
                continue;
            }
            let mut a = HostAddress::from_text(ip, port);
            // 只按地址本身去重（不管端口）：TXT 入口拨到的 IP 已经带着自己
            // 的端口记过成功（步骤 2），这里再用顶层端口记一条会把同一个
            // IP 存成两行、下次白拨一次错端口。
            if entry.addresses.iter().any(|x| x.value.eq_ignore_ascii_case(a.value.trim())) {
                continue;
            }
            // 同族里没成功过的旧地址已经不可信，替换掉而不是堆积。
            entry
                .addresses
                .retain(|x| !(x.kind == a.kind && x.last_ok == 0));
            a.last_ok = 0;
            entry.addresses.push(a);
        }

        // 4) 用户敲的那串字本身也要留着：域名连着连着，IP 变了还能回头查它。
        let typed = HostAddress::from_text(value, port);
        if !value.is_empty()
            && !entry.addresses.iter().any(|x| x.same_as(&typed))
            && entry.addresses.len() < 8
        {
            entry.addresses.push(typed);
        }

        entry.addresses.truncate(8);

        // 5) 已存在同一台机器的临时记录（key 为空且地址有交集）并进来。
        let folds: Vec<usize> = self
            .hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                h.key.is_empty()
                    && h.addresses
                        .iter()
                        .any(|a| entry.addresses.iter().any(|b| a.same_as(b)))
            })
            .map(|(i, _)| i)
            .collect();
        for i in folds.into_iter().rev() {
            let old = self.hosts.remove(i);
            if entry.name.trim().is_empty() && !old.name.trim().is_empty() {
                entry.name = old.name;
            }
            for a in old.addresses {
                if !entry.addresses.iter().any(|b| b.same_as(&a)) {
                    entry.addresses.push(a);
                }
            }
        }
        self.hosts.insert(0, entry);
        self.hosts.sort_by(|a, b| b.used_at.cmp(&a.used_at));
        self.hosts.truncate(20);
        self.save();
    }

    /// 主机上报了自己的地址表：整族替换。
    ///
    /// 报文里出现的那一族是**全量**的，所以不在表里的地址就等于主机已经没有了，
    /// 哪怕它上次成功过（换了网卡、关了 IPv6、前缀变了）。
    pub fn apply_host_addrs(
        &mut self,
        fingerprint: &str,
        model: &str,
        value: &str,
        port: u16,
        addrs: &[(u8, String)],
    ) {
        if fingerprint.is_empty() || addrs.is_empty() {
            return;
        }
        let port = if port == 0 { DEFAULT_PORT } else { port };
        let Some(entry) = self
            .hosts
            .iter_mut()
            .find(|h| h.key.eq_ignore_ascii_case(fingerprint))
        else {
            // 指纹还没落盘（比如刚配对完）：等 remember_connected 之后再补。
            return;
        };
        if !model.trim().is_empty() {
            entry.model = model.trim().to_string();
        }

        let reported: Vec<HostAddress> = addrs
            .iter()
            .filter_map(|(family, text)| {
                AddressKind::from_family(*family).map(|k| HostAddress::new(k, text, port))
            })
            .filter(|a| !a.value.trim().is_empty())
            .collect();
        let families: Vec<AddressKind> = reported.iter().map(|a| a.kind).collect();

        // 报文提到的那几族：整族替换（保留端口信息，别把用户改过的端口冲掉）。
        entry.addresses.retain(|a| {
            if !families.contains(&a.kind) {
                return true;
            }
            reported.iter().any(|r| r.same_as(a))
                || (a.kind == AddressKind::Name)
        });
        for r in reported {
            if !entry.addresses.iter().any(|a| a.same_as(&r)) {
                entry.addresses.push(r);
            }
        }
        // 用户敲进来的那串（可能是域名）一定留着。
        let typed = HostAddress::from_text(value, port);
        if !value.trim().is_empty() && !entry.addresses.iter().any(|a| a.same_as(&typed)) {
            entry.addresses.push(typed);
        }
        entry.addresses.truncate(8);
        self.save();
    }

    pub fn rename(&mut self, id: &str, name: &str) {
        if let Some(h) = self.hosts.iter_mut().find(|h| h.id() == id) {
            h.name = name.trim().to_string();
            self.save();
        }
    }

    pub fn forget(&mut self, id: &str) {
        self.hosts.retain(|h| h.id() != id);
        self.save();
    }

    /// 连不上时记一笔：下次同族里别的入口先试。
    pub fn note_failure(&mut self, value: &str, port: u16) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let port = if port == 0 { DEFAULT_PORT } else { port };
        let now = now_ms();
        let mut touched = false;
        for h in &mut self.hosts {
            for a in &mut h.addresses {
                if a.value.eq_ignore_ascii_case(value) && a.port == port {
                    a.last_fail = now;
                    touched = true;
                }
            }
        }
        if touched {
            self.save();
        }
    }
}

/// 0.6.1 的 `recent.json` 元素（只有这几个字段，多余的忽略）。
#[derive(Deserialize)]
struct LegacyRecent {
    address: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    ip: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book_with(hosts: Vec<SavedHost>) -> HostBook {
        HostBook { hosts }
    }

    fn addr(kind: AddressKind, value: &str) -> HostAddress {
        HostAddress::new(kind, value, DEFAULT_PORT)
    }

    #[test]
    fn kinds_are_recognised() {
        assert_eq!(AddressKind::of("192.168.1.5"), AddressKind::Ipv4);
        assert_eq!(AddressKind::of("2001:db8::61"), AddressKind::Ipv6);
        assert_eq!(AddressKind::of("[2001:db8::61]"), AddressKind::Ipv6);
        assert_eq!(AddressKind::of("pc.example.com"), AddressKind::Name);
    }

    #[test]
    fn order_is_v4_then_v6_then_name() {
        let h = SavedHost {
            key: "a".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![
                addr(AddressKind::Name, "pc.example.com"),
                addr(AddressKind::Ipv6, "2001:db8::1"),
                addr(AddressKind::Ipv4, "192.168.1.5"),
            ],
            used_at: 1,
        };
        let order: Vec<_> = h.attempt_order().into_iter().map(|a| a.value).collect();
        assert_eq!(order, vec!["192.168.1.5", "2001:db8::1", "pc.example.com"]);
    }

    #[test]
    fn last_successful_goes_first() {
        let mut v4 = addr(AddressKind::Ipv4, "192.168.1.5");
        v4.last_ok = 10;
        let h = SavedHost {
            key: "a".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![v4, addr(AddressKind::Ipv6, "2001:db8::1")],
            used_at: 1,
        };
        assert_eq!(h.attempt_order()[0].value, "192.168.1.5");
    }

    #[test]
    fn failed_literal_is_demoted_behind_untried_one() {
        let mut bad = addr(AddressKind::Ipv4, "192.168.1.5");
        bad.last_fail = 5;
        let h = SavedHost {
            key: "a".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![bad, addr(AddressKind::Ipv4, "10.0.0.9")],
            used_at: 1,
        };
        let order: Vec<_> = h.attempt_order().into_iter().map(|a| a.value).collect();
        assert_eq!(order, vec!["10.0.0.9", "192.168.1.5"]);
    }

    #[test]
    fn connecting_by_ip_merges_into_the_domain_row() {
        let mut book = book_with(vec![SavedHost {
            key: "fp1".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![addr(AddressKind::Name, "pc.example.com")],
            used_at: 1,
        }]);
        book.remember_connected("fp1", "GAME", "pc.example.com", DEFAULT_PORT, "192.168.1.5", &[]);
        book.remember_connected("fp1", "GAME", "192.168.1.5", DEFAULT_PORT, "192.168.1.5", &[]);
        assert_eq!(book.hosts.len(), 1);
        assert_eq!(book.hosts[0].addresses.len(), 2);
        assert_eq!(book.hosts[0].title(), "GAME");
    }

    #[test]
    fn temp_row_with_same_address_is_absorbed() {
        let mut book = book_with(vec![SavedHost {
            key: String::new(),
            name: "我的电脑".into(),
            model: String::new(),
            addresses: vec![addr(AddressKind::Ipv4, "192.168.1.5")],
            used_at: 1,
        }]);
        book.remember_connected("fp9", "GAME", "192.168.1.5", DEFAULT_PORT, "192.168.1.5", &[]);
        assert_eq!(book.hosts.len(), 1);
        assert_eq!(book.hosts[0].key, "fp9");
        // 用户改过的名字要跟着并过来。
        assert_eq!(book.hosts[0].name, "我的电脑");
    }

    #[test]
    fn dns_answer_fills_both_families() {
        let mut book = book_with(vec![SavedHost {
            key: "fp1".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![addr(AddressKind::Name, "pc.example.com")],
            used_at: 1,
        }]);
        book.remember_connected(
            "fp1",
            "GAME",
            "pc.example.com",
            DEFAULT_PORT,
            "192.168.1.5",
            &["192.168.1.5".into(), "2001:db8::61".into()],
        );
        let kinds: Vec<_> = book.hosts[0].addresses.iter().map(|a| a.kind).collect();
        assert!(kinds.contains(&AddressKind::Ipv4));
        assert!(kinds.contains(&AddressKind::Ipv6));
    }

    #[test]
    fn host_report_replaces_a_family() {
        let mut book = book_with(vec![SavedHost {
            key: "fp1".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![
                addr(AddressKind::Ipv4, "192.168.1.5"),
                addr(AddressKind::Ipv6, "2001:db8::old"),
            ],
            used_at: 1,
        }]);
        book.apply_host_addrs(
            "fp1",
            "GAME",
            "pc.example.com",
            DEFAULT_PORT,
            &[(ADDR_V4, "192.0.2.61".into()), (ADDR_V6, "2001:db8::new".into())],
        );
        let values: Vec<_> = book.hosts[0].addresses.iter().map(|a| a.value.clone()).collect();
        assert!(values.contains(&"192.0.2.61".to_string()));
        assert!(values.contains(&"2001:db8::new".to_string()));
        assert!(!values.contains(&"192.168.1.5".to_string()));
        assert!(!values.contains(&"2001:db8::old".to_string()));
        assert_eq!(book.hosts[0].model, "GAME");
    }

    #[test]
    fn order_for_reuses_a_known_row() {
        let mut v6 = addr(AddressKind::Ipv6, "2001:db8::1");
        v6.last_ok = 7;
        let book = book_with(vec![SavedHost {
            key: "fp1".into(),
            name: String::new(),
            model: String::new(),
            addresses: vec![addr(AddressKind::Ipv4, "10.0.0.9"), v6],
            used_at: 1,
        }]);
        let order = book.order_for("10.0.0.9", DEFAULT_PORT);
        assert_eq!(order.len(), 2);
        // 上次成功的是 IPv6，所以它排第一 —— 和安卓端一致。
        assert_eq!(order[0].value, "2001:db8::1");
    }
}
