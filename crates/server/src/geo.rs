//! 数据面来源国家黑白名单：本地 DB-IP Lite CSV 加载、区间匹配与热重载。
//!
//! 设计见 `docs/implementation-plan/11-geo-ip-acl.md`。这里只做三件事：
//! 1. 把 `country-v4.csv(.gz)` / `country-v6.csv(.gz)` 解析成有序区间表；
//! 2. 按归一化后的来源 IP 做二分查找；
//! 3. 维护「最近一份可用快照」与健康状态，供执行点、指标和 CLI 使用。
//!
//! 不联网、不自动下载；`.gz` 用纯 Rust 的 flate2 解压，不引入系统 zlib。

use std::io::{BufRead, BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use tokio_util::sync::CancellationToken;

/// 单个文件（压缩前或解压后）上限；DB-IP Country Lite 远小于此值
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 两个文件合计的行数上限，防止误放超大文件把内存打满
const MAX_ROWS: usize = 5_000_000;
/// 单个隧道的国家名单上限
const MAX_COUNTRIES: usize = 250;
/// 库文件超过这个年龄就在 UI/指标上告警（不阻断）
pub const STALE_AFTER_SECS: i64 = 90 * 24 * 3600;

const V4_FILE: &str = "country-v4.csv";
const V6_FILE: &str = "country-v6.csv";

/// 库文件基名；实际文件可以是 `.csv`（未压缩）或 `.csv.gz`
pub(crate) const LIBRARY_FILES: [&str; 2] = [V4_FILE, V6_FILE];

/// 解析实际使用的库文件：优先未压缩 `.csv`，否则 `.csv.gz`
pub(crate) fn resolve_file(dir: &Path, base: &str) -> Option<PathBuf> {
    let plain = dir.join(base);
    if plain.is_file() {
        return Some(plain);
    }
    let gz = dir.join(format!("{base}.gz"));
    gz.is_file().then_some(gz)
}

/// ISO 3166-1 alpha-2（含 `XK`），必须保持字典序以支持二分查找
///
/// 管理面也用它生成国家名单的候选（`parts::country_options`），两边只有这一份清单。
pub(crate) static ISO_ALPHA2: &[&str] = &[
    "AD", "AE", "AF", "AG", "AI", "AL", "AM", "AO", "AQ", "AR", "AS", "AT", "AU", "AW", "AX", "AZ",
    "BA", "BB", "BD", "BE", "BF", "BG", "BH", "BI", "BJ", "BL", "BM", "BN", "BO", "BQ", "BR", "BS",
    "BT", "BV", "BW", "BY", "BZ", "CA", "CC", "CD", "CF", "CG", "CH", "CI", "CK", "CL", "CM", "CN",
    "CO", "CR", "CU", "CV", "CW", "CX", "CY", "CZ", "DE", "DJ", "DK", "DM", "DO", "DZ", "EC", "EE",
    "EG", "EH", "ER", "ES", "ET", "FI", "FJ", "FK", "FM", "FO", "FR", "GA", "GB", "GD", "GE", "GF",
    "GG", "GH", "GI", "GL", "GM", "GN", "GP", "GQ", "GR", "GS", "GT", "GU", "GW", "GY", "HK", "HM",
    "HN", "HR", "HT", "HU", "ID", "IE", "IL", "IM", "IN", "IO", "IQ", "IR", "IS", "IT", "JE", "JM",
    "JO", "JP", "KE", "KG", "KH", "KI", "KM", "KN", "KP", "KR", "KW", "KY", "KZ", "LA", "LB", "LC",
    "LI", "LK", "LR", "LS", "LT", "LU", "LV", "LY", "MA", "MC", "MD", "ME", "MF", "MG", "MH", "MK",
    "ML", "MM", "MN", "MO", "MP", "MQ", "MR", "MS", "MT", "MU", "MV", "MW", "MX", "MY", "MZ", "NA",
    "NC", "NE", "NF", "NG", "NI", "NL", "NO", "NP", "NR", "NU", "NZ", "OM", "PA", "PE", "PF", "PG",
    "PH", "PK", "PL", "PM", "PN", "PR", "PS", "PT", "PW", "PY", "QA", "RE", "RO", "RS", "RU", "RW",
    "SA", "SB", "SC", "SD", "SE", "SG", "SH", "SI", "SJ", "SK", "SL", "SM", "SN", "SO", "SR", "SS",
    "ST", "SV", "SX", "SY", "SZ", "TC", "TD", "TF", "TG", "TH", "TJ", "TK", "TL", "TM", "TN", "TO",
    "TR", "TT", "TV", "TW", "TZ", "UA", "UG", "UM", "US", "UY", "UZ", "VA", "VC", "VE", "VG", "VI",
    "VN", "VU", "WF", "WS", "XK", "YE", "YT", "ZA", "ZM", "ZW",
];

/// 国家/地区码（两字节大写 ASCII）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Country([u8; 2]);

impl Country {
    pub fn parse(text: &str) -> Result<Self> {
        let code = Self::parse_shape(text)?;
        if ISO_ALPHA2.binary_search(&code.as_str()).is_err() {
            bail!("未知的 ISO 3166-1 国家码: {code}");
        }
        Ok(Self::from_str_unchecked(&code))
    }

    /// 解析库文件里的国家码：只校验「两位字母」
    ///
    /// 供应商偶尔会出现未收录进 ISO 列表的代码；若因此让整库加载失败，
    /// 已配置国家名单的服务端会直接起不来。这类代码不可能出现在用户名单里
    /// （名单走 [`Country::parse`] 的严格校验），放行不会放宽任何策略。
    fn parse_library(text: &str) -> Result<Self> {
        let code = Self::parse_shape(text)?;
        Ok(Self::from_str_unchecked(&code))
    }

    /// 运营 / UI 里常写成小写（cn、hk），落库前统一成大写
    fn parse_shape(text: &str) -> Result<String> {
        let text = text.trim().to_ascii_uppercase();
        if text.len() != 2 || !text.bytes().all(|byte| byte.is_ascii_uppercase()) {
            bail!("国家码必须是两位字母: {text:?}");
        }
        Ok(text)
    }

    fn from_str_unchecked(code: &str) -> Self {
        let mut bytes = [0u8; 2];
        bytes.copy_from_slice(code.as_bytes());
        Self(bytes)
    }
}

impl std::fmt::Display for Country {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 构造时已校验为 ASCII
        f.write_str(std::str::from_utf8(&self.0).unwrap_or("??"))
    }
}

/// 把逗号分隔的国家名单规范化：去空白、转大写、去重，非法项直接报错
pub fn normalize_list(text: &str) -> Result<String> {
    let mut codes: Vec<Country> = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let code = Country::parse(part)?;
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    if codes.len() > MAX_COUNTRIES {
        bail!("国家名单最多 {MAX_COUNTRIES} 项");
    }
    Ok(codes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(","))
}

fn parse_list(text: &str) -> Result<Vec<Country>> {
    let normalized = normalize_list(text)?;
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    normalized
        .split(',')
        .map(Country::parse)
        .collect::<Result<Vec<_>>>()
}

/// 国家码全集（两位大写字母：26×26 = 676）压成的比特集
///
/// 判定从「≤250 次逐元素比较」变成两次位测试，合成本身只是一串 `|` 与 `&`。
/// 704 位（11 个 `u64`）留了余量：即便将来放宽到三位码也不用改布局。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CountrySet([u64; Self::WORDS]);

impl CountrySet {
    const WORDS: usize = 11;
    const BITS: usize = 676;

    fn slot(country: Country) -> (usize, u64) {
        // `Country` 构造时已校验为两位大写 ASCII，索引必然落在 0..676
        let index = (country.0[0] - b'A') as usize * 26 + (country.0[1] - b'A') as usize;
        debug_assert!(index < Self::BITS);
        (index / 64, 1u64 << (index % 64))
    }

    fn insert(&mut self, country: Country) {
        let (word, bit) = Self::slot(country);
        self.0[word] |= bit;
    }

    pub fn contains(&self, country: Country) -> bool {
        let (word, bit) = Self::slot(country);
        self.0[word] & bit != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }

    pub fn union(self, other: Self) -> Self {
        let mut out = self;
        for (slot, add) in out.0.iter_mut().zip(other.0) {
            *slot |= add;
        }
        out
    }

    pub fn intersection(self, other: Self) -> Self {
        let mut out = self;
        for (slot, keep) in out.0.iter_mut().zip(other.0) {
            *slot &= keep;
        }
        out
    }

    fn of(codes: &[Country]) -> Self {
        let mut set = Self::default();
        for code in codes {
            set.insert(*code);
        }
        set
    }
}

/// 一次库查询的结论：国家 / 本地特殊地址 / 未知公网
///
/// 全局与隧道两级规则共享同一个结论——「查一次库、判两次位」是这次改造的硬要求，
/// 两级各查一次会把库查询翻倍（见设计文档 D4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Country(Country),
    /// 私网 / 回环 / 链路本地 / CGNAT / ULA，且库里没有覆盖
    Local,
    /// 公网，但库里查不到
    Unknown,
}

impl Class {
    /// 日志与 UI 用的短标签
    pub fn label(self) -> String {
        match self {
            Self::Country(code) => code.to_string(),
            Self::Local => "local".to_string(),
            Self::Unknown => "unknown".to_string(),
        }
    }
}

/// 编译后的国家规则：`deny` 优先，`allow` 为空表示不限
///
/// `parse` 之后不再分配；热路径只做位测试。`allow_empty` 必须与 `allow.is_empty()`
/// 区分开：两级合成本身会产生「交集为空」的 `allow`，那表示**拒绝一切**而不是不限。
#[derive(Debug, Clone)]
pub struct CompiledRule {
    allow: CountrySet,
    deny: CountrySet,
    /// `true` 表示没有允许名单（不限）；`false` 且 `allow` 为空 = 全部拒绝
    allow_empty: bool,
    deny_all: bool,
}

impl CompiledRule {
    pub fn parse(allow: &str, deny: &str) -> Result<Self> {
        let allow = parse_list(allow)?;
        let deny = parse_list(deny)?;
        Ok(Self {
            allow: CountrySet::of(&allow),
            deny: CountrySet::of(&deny),
            allow_empty: allow.is_empty(),
            deny_all: false,
        })
    }

    /// 规则解析失败时的兜底：拒绝一切
    pub fn deny_all() -> Self {
        Self {
            allow: CountrySet::default(),
            deny: CountrySet::default(),
            allow_empty: true,
            deny_all: true,
        }
    }

    /// 未启用（两列都空）：调用方可以在此直接放行，不必查库
    pub fn is_open(&self) -> bool {
        !self.deny_all && self.allow_empty && self.deny.is_empty()
    }

    /// 单条规则的判定；`Local` 只在 allow 模式下享受豁免
    pub fn decide(&self, class: Class) -> bool {
        if self.deny_all {
            return false;
        }
        if let Class::Country(code) = class
            && self.deny.contains(code)
        {
            return false;
        }
        if self.allow_empty {
            return true;
        }
        match class {
            Class::Country(code) => self.allow.contains(code),
            Class::Local => true,
            Class::Unknown => false,
        }
    }

    /// 被拒原因（只用于日志，拒绝路径才调用）
    pub fn deny_cause(&self, class: Class) -> &'static str {
        if self.deny_all {
            return "规则非法，已按拒绝一切处理";
        }
        if let Class::Country(code) = class
            && self.deny.contains(code)
        {
            return "在拒绝名单内";
        }
        match class {
            Class::Unknown => "国家未知，允许名单模式下按拒绝处理",
            _ => "不在允许名单内",
        }
    }

    /// 来源地址判定（查库 + 位测试）
    ///
    /// 生产路径直接用 [`GeoStore::classify`] + [`Self::decide`]（两级共享一次分类），
    /// 这个便捷封装只给单测用。
    #[cfg(test)]
    pub fn permits(&self, ip: IpAddr, geo: &GeoStore) -> bool {
        self.decide(geo.classify(ip))
    }

    /// 两级合成：`deny` 并集 + `allow` 交集，隧道只能收窄、不能放宽
    ///
    /// 等价于 `global.decide(class) && own.decide(class)`（单测穷举钉住）。
    /// 一侧 allow 为空时取另一侧；两侧都空才等价于「不限」。
    pub fn compose(global: &Self, own: &Self) -> Self {
        let allow = match (global.allow_empty, own.allow_empty) {
            (true, true) => CountrySet::default(),
            (true, false) => own.allow,
            (false, true) => global.allow,
            (false, false) => global.allow.intersection(own.allow),
        };
        Self {
            allow,
            deny: global.deny.union(own.deny),
            allow_empty: global.allow_empty && own.allow_empty,
            deny_all: global.deny_all || own.deny_all,
        }
    }
}

/// 两份 allow 名单是否「都非空且没有交集」（写入时的黄条告警依据）
///
/// 这种隧道在 AND 语义下会拒绝所有公网来源：写入不阻断（逐批收紧的中间态很常见），
/// 但必须让管理员看见，否则就是「配了却不生效」的经典谜题。
pub fn allow_disjoint(global: &str, tunnel: &str) -> Result<bool> {
    let global = CompiledRule::parse(global, "")?;
    let tunnel = CompiledRule::parse(tunnel, "")?;
    if global.allow_empty || tunnel.allow_empty {
        return Ok(false);
    }
    Ok(global.allow.intersection(tunnel.allow).is_empty())
}

/// 私网 / 回环 / 链路本地 / CGNAT / ULA：Geo 库通常没有这些条目，
/// 只有在「查表为空」时才按这里放行，避免把本地访问一起拒掉。
fn is_local_or_special(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// `::ffff:a.b.c.d` 统一成 v4，避免双栈监听下规则不命中
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(_) => ip,
    }
}

/// 不可变的有序区间表
#[derive(Debug)]
pub struct GeoIndex {
    v4: Vec<(u32, u32, Country)>,
    v6: Vec<(u128, u128, Country)>,
    source_stamp: (i64, u64),
    built_at: i64,
    v4_rows: usize,
    v6_rows: usize,
    source_bytes: u64,
}

impl GeoIndex {
    fn load(dir: &Path) -> Result<Self> {
        let v4_path = resolve_file(dir, V4_FILE);
        let v6_path = resolve_file(dir, V6_FILE);
        let mut present = false;
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        let mut source_bytes = 0u64;
        let mut max_mtime_ms = 0i64;

        if let Some(path) = &v4_path {
            present = true;
            let (mtime, size) = file_stamp(path)?;
            source_bytes += size;
            max_mtime_ms = max_mtime_ms.max(mtime);
            v4 = parse_v4(path)?;
        }
        if let Some(path) = &v6_path {
            present = true;
            let (mtime, size) = file_stamp(path)?;
            source_bytes += size;
            max_mtime_ms = max_mtime_ms.max(mtime);
            v6 = parse_v6(path)?;
        }
        if !present {
            bail!(
                "缺少 GeoIP 库文件：{V4_FILE}(.gz) 或 {V6_FILE}(.gz)（目录 {}）",
                dir.display()
            );
        }
        if v4.len() + v6.len() > MAX_ROWS {
            bail!("GeoIP 库行数超过上限 {MAX_ROWS}");
        }

        Ok(Self {
            v4_rows: v4.len(),
            v6_rows: v6.len(),
            v4,
            v6,
            source_stamp: (max_mtime_ms, source_bytes),
            built_at: max_mtime_ms / 1000,
            source_bytes,
        })
    }

    /// 查单个地址的国家（未加载/查不到返回 `None`）
    pub fn lookup(&self, ip: IpAddr) -> Option<Country> {
        match normalize_ip(ip) {
            IpAddr::V4(v4) => lookup_range(&self.v4, u32::from(v4)),
            IpAddr::V6(v6) => lookup_range(&self.v6, u128::from(v6)),
        }
    }
}

fn lookup_range<T: Ord + Copy>(rows: &[(T, T, Country)], ip: T) -> Option<Country> {
    let index = rows.partition_point(|(start, _, _)| *start <= ip);
    if index == 0 {
        return None;
    }
    let (start, end, country) = rows[index - 1];
    (ip >= start && ip <= end).then_some(country)
}

fn file_stamp(path: &Path) -> Result<(i64, u64)> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("读取 GeoIP 文件信息失败: {}", path.display()))?;
    if meta.len() > MAX_FILE_BYTES {
        bail!(
            "GeoIP 文件过大（{} > {} 字节）: {}",
            meta.len(),
            MAX_FILE_BYTES,
            path.display()
        );
    }
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Ok((mtime_ms, meta.len()))
}

/// 打开库文件：`.gz` 透明解压，并限制解压后的字节数，防止压缩炸弹。
fn open_library(path: &Path) -> Result<Box<dyn BufRead>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("打开 GeoIP 文件失败: {}", path.display()))?;
    let raw: Box<dyn Read> = if path.extension().and_then(|ext| ext.to_str()) == Some("gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    Ok(Box::new(BufReader::new(LimitedReader::new(
        raw,
        MAX_FILE_BYTES,
    ))))
}

/// 解压后字节数上限；超过即报错，避免 gzip 炸弹把内存打满
struct LimitedReader<R> {
    inner: R,
    limit: u64,
    read: u64,
}

impl<R> LimitedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            read: 0,
        }
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("GeoIP 文件解压后超过 {} 字节上限", self.limit),
            ));
        }
        Ok(n)
    }
}

fn parse_v4(path: &Path) -> Result<Vec<(u32, u32, Country)>> {
    let reader = open_library(path)?;
    let mut rows = Vec::new();
    let mut first_data = true;
    for (index, line) in reader.lines().enumerate() {
        let line_no = index + 1;
        let line = line.with_context(|| format!("读取 {} 第 {line_no} 行失败", path.display()))?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let is_first = first_data;
        first_data = false;
        let mut fields = line.split(',');
        let start = fields.next().unwrap_or("").trim().trim_matches('"');
        let end = fields.next().unwrap_or("").trim().trim_matches('"');
        let code = fields.next().unwrap_or("").trim().trim_matches('"');
        let (Ok(start), Ok(end)) = (start.parse::<Ipv4Addr>(), end.parse::<Ipv4Addr>()) else {
            if is_first && !start.is_empty() {
                // 供应商表头：首列不是 IP，跳过
                continue;
            }
            bail!("{}:{line_no}: 无法解析 IPv4 起止地址", path.display());
        };
        let country = Country::parse_library(code)
            .with_context(|| format!("{}:{line_no}", path.display()))?;
        let (start, end) = (u32::from(start), u32::from(end));
        if start > end {
            bail!("{}:{line_no}: 起始地址大于结束地址", path.display());
        }
        rows.push((start, end, country));
        if rows.len() > MAX_ROWS {
            bail!("GeoIP 库行数超过上限 {MAX_ROWS}");
        }
    }
    finish_rows(rows, path)
}

fn parse_v6(path: &Path) -> Result<Vec<(u128, u128, Country)>> {
    let reader = open_library(path)?;
    let mut rows = Vec::new();
    let mut first_data = true;
    for (index, line) in reader.lines().enumerate() {
        let line_no = index + 1;
        let line = line.with_context(|| format!("读取 {} 第 {line_no} 行失败", path.display()))?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let is_first = first_data;
        first_data = false;
        let mut fields = line.split(',');
        let start = fields.next().unwrap_or("").trim().trim_matches('"');
        let end = fields.next().unwrap_or("").trim().trim_matches('"');
        let code = fields.next().unwrap_or("").trim().trim_matches('"');
        let (Ok(start), Ok(end)) = (start.parse::<Ipv6Addr>(), end.parse::<Ipv6Addr>()) else {
            if is_first && !start.is_empty() {
                continue;
            }
            bail!("{}:{line_no}: 无法解析 IPv6 起止地址", path.display());
        };
        let country = Country::parse_library(code)
            .with_context(|| format!("{}:{line_no}", path.display()))?;
        let (start, end) = (u128::from(start), u128::from(end));
        if start > end {
            bail!("{}:{line_no}: 起始地址大于结束地址", path.display());
        }
        rows.push((start, end, country));
        if rows.len() > MAX_ROWS {
            bail!("GeoIP 库行数超过上限 {MAX_ROWS}");
        }
    }
    finish_rows(rows, path)
}

fn finish_rows<T: Ord + Copy>(
    mut rows: Vec<(T, T, Country)>,
    path: &Path,
) -> Result<Vec<(T, T, Country)>> {
    rows.sort_by_key(|(start, _, _)| *start);
    for window in rows.windows(2) {
        let (_, prev_end, _) = window[0];
        let (next_start, _, _) = window[1];
        if next_start <= prev_end {
            bail!(
                "{}: 存在重叠区间（下一段起点 <= 上一段终点）",
                path.display()
            );
        }
    }
    Ok(rows)
}

/// 全局共享的 GeoIP 状态：最近一份可用快照 + 健康信息
pub struct GeoStore {
    dir: PathBuf,
    state: RwLock<GeoState>,
    generation: AtomicU64,
}

#[derive(Default)]
struct GeoState {
    index: Option<Arc<GeoIndex>>,
    last_error: Option<String>,
    loaded_at: Option<i64>,
}

/// 供 CLI / 管理面展示的状态
#[derive(Debug, Clone)]
pub struct GeoStatus {
    pub loaded: bool,
    pub last_error: Option<String>,
    pub v4_rows: usize,
    pub v6_rows: usize,
    pub built_at: Option<i64>,
    pub loaded_at: Option<i64>,
    pub generation: u64,
    pub source_bytes: u64,
    pub stale: bool,
}

impl GeoStore {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            state: RwLock::new(GeoState::default()),
            generation: AtomicU64::new(0),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.state
            .read()
            .map(|state| state.index.is_some())
            .unwrap_or(false)
    }

    /// 查单个地址的国家（未加载/查不到返回 `None`）
    ///
    /// 数据面走 [`Self::classify`]（还区分私网与未知公网）；这里保留给测试与诊断用。
    #[cfg(test)]
    pub fn lookup(&self, ip: IpAddr) -> Option<Country> {
        // 锁中毒也继续用最后一份快照：deny 模式下返回 `None` 等于静默放行，不能这么失效
        let state = self.state.read().unwrap_or_else(|err| err.into_inner());
        state.index.as_deref()?.lookup(ip)
    }

    /// 一次分类：`Country` / `Local` / `Unknown`
    ///
    /// 热路径专用。这里**不克隆** `Arc<GeoIndex>`（改造前每包两次原子增减），
    /// 读锁覆盖二分期间即可——写侧只有库热重载那一次。
    pub fn classify(&self, ip: IpAddr) -> Class {
        let country = {
            let state = self.state.read().unwrap_or_else(|err| err.into_inner());
            match state.index.as_deref() {
                Some(index) => index.lookup(ip),
                None => None,
            }
        };
        match country {
            Some(code) => Class::Country(code),
            None if is_local_or_special(ip) => Class::Local,
            None => Class::Unknown,
        }
    }

    /// 库快照代际：每成功加载一次 +1（状态展示用；上层如有按 IP 的缓存须以它为键之一）
    #[cfg(test)]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// 加载（或重载）库文件；成功后整体替换快照，失败保留上一份
    pub fn load(&self) -> Result<GeoStatus> {
        match GeoIndex::load(&self.dir) {
            Ok(index) => {
                let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let status = GeoStatus {
                    loaded: true,
                    last_error: None,
                    v4_rows: index.v4_rows,
                    v6_rows: index.v6_rows,
                    built_at: Some(index.built_at),
                    loaded_at: Some(now_secs()),
                    generation,
                    source_bytes: index.source_bytes,
                    stale: is_stale(index.built_at),
                };
                let mut state = self
                    .state
                    .write()
                    .map_err(|_| anyhow::anyhow!("GeoIP 状态锁已损坏"))?;
                state.index = Some(Arc::new(index));
                state.last_error = None;
                state.loaded_at = status.loaded_at;
                Ok(status)
            }
            Err(err) => {
                let message = format!("{err:#}");
                crate::metrics::geo_load_error_inc();
                if let Ok(mut state) = self.state.write() {
                    state.last_error = Some(message);
                }
                Err(err)
            }
        }
    }

    pub fn status(&self) -> GeoStatus {
        let state = match self.state.read() {
            Ok(state) => state,
            Err(_) => {
                return GeoStatus {
                    loaded: false,
                    last_error: Some("GeoIP 状态锁已损坏".to_string()),
                    v4_rows: 0,
                    v6_rows: 0,
                    built_at: None,
                    loaded_at: None,
                    generation: self.generation.load(Ordering::Relaxed),
                    source_bytes: 0,
                    stale: false,
                };
            }
        };
        let index = state.index.as_deref();
        GeoStatus {
            loaded: index.is_some(),
            last_error: state.last_error.clone(),
            v4_rows: index.map(|index| index.v4_rows).unwrap_or(0),
            v6_rows: index.map(|index| index.v6_rows).unwrap_or(0),
            built_at: index.map(|index| index.built_at),
            loaded_at: state.loaded_at,
            generation: self.generation.load(Ordering::Relaxed),
            source_bytes: index.map(|index| index.source_bytes).unwrap_or(0),
            stale: index.map(|index| is_stale(index.built_at)).unwrap_or(false),
        }
    }

    /// 文件签名是否与当前快照不同（只比较，不加载）
    ///
    /// 未加载过时：只有库文件真正出现（且非空）才触发一次加载；仍然缺失时返回 `false`，
    /// 避免每 60s 空转。这样「启动时没有库、运行中补放文件」也能自动生效。
    pub fn needs_reload(&self) -> bool {
        let stamp = source_stamp(&self.dir);
        let Ok(state) = self.state.read() else {
            return false;
        };
        match state.index.as_ref() {
            Some(index) => index.source_stamp != stamp,
            None => stamp != (0, 0),
        }
    }

    /// 每 60s 检查一次文件变化；需要 `Arc<GeoStore>`
    pub fn spawn_watch(self: &Arc<Self>, cancel: CancellationToken) {
        let geo = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        // 先比较文件签名，只有变了才进阻塞线程解析一次；
                        // 不在 runtime 线程上直接解析几十 MB 的 CSV。
                        if !geo.needs_reload() {
                            continue;
                        }
                        let load = Arc::clone(&geo);
                        match tokio::task::spawn_blocking(move || load.load()).await {
                            Ok(Ok(status)) => tracing::info!(
                                v4_rows = status.v4_rows,
                                v6_rows = status.v6_rows,
                                built_at = ?status.built_at,
                                "GeoIP 库已热重载"
                            ),
                            Ok(Err(err)) => tracing::error!(
                                error = %format!("{err:#}"),
                                "GeoIP 库重载失败，保留上一份可用快照"
                            ),
                            Err(err) => tracing::error!(error = %err, "GeoIP 重载任务失败"),
                        }
                    }
                }
            }
        });
    }
}

fn source_stamp(dir: &Path) -> (i64, u64) {
    let mut max_mtime_ms = 0i64;
    let mut total = 0u64;
    for base in LIBRARY_FILES {
        let Some(path) = resolve_file(dir, base) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        total += meta.len();
        if let Ok(modified) = meta.modified()
            && let Ok(duration) = modified.duration_since(UNIX_EPOCH)
        {
            max_mtime_ms = max_mtime_ms.max(duration.as_millis().min(i64::MAX as u128) as i64);
        }
    }
    (max_mtime_ms, total)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn is_stale(built_at: i64) -> bool {
    built_at > 0 && now_secs().saturating_sub(built_at) > STALE_AFTER_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-test-{}-{}-{}",
            std::process::id(),
            tag,
            seq
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        dir
    }

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).expect("写测试文件");
    }

    fn store_with(v4: &str, v6: &str) -> (GeoStore, PathBuf) {
        let dir = temp_dir("store");
        if !v4.is_empty() {
            write(&dir, V4_FILE, v4);
        }
        if !v6.is_empty() {
            write(&dir, V6_FILE, v6);
        }
        let store = GeoStore::new(dir.clone());
        store.load().expect("加载测试库");
        (store, dir)
    }

    #[test]
    fn parses_header_comments_and_extra_columns() {
        let (store, dir) = store_with(
            "start_ip,end_ip,country_code,extra\n# comment\n203.0.113.0,203.0.113.255,CN,abc\n\
             \"198.51.100.0\",\"198.51.100.255\",\"US\"\n",
            "",
        );
        assert_eq!(
            store
                .lookup("203.0.113.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("CN".to_string())
        );
        // 供应商有时给字段加引号，不能因此整库加载失败
        assert_eq!(
            store
                .lookup("198.51.100.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("US".to_string())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_overlapping_ranges() {
        let dir = temp_dir("overlap");
        write(
            &dir,
            V4_FILE,
            "203.0.113.0,203.0.113.255,CN\n203.0.113.100,203.0.113.200,US\n",
        );
        let store = GeoStore::new(dir.clone());
        let err = store.load().expect_err("重叠必须报错");
        assert!(format!("{err:#}").contains("重叠"));
        assert!(!store.is_loaded());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn library_accepts_unknown_two_letter_code_but_lists_do_not() {
        // 供应商给了未收录的两位码：整库必须还能加载（否则配置过名单的服务端起不来）
        let (store, dir) = store_with("203.0.113.0,203.0.113.255,QQ\n", "");
        assert_eq!(
            store
                .lookup("203.0.113.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("QQ".to_string())
        );
        // 这类码不可能出现在用户名单里：名单走严格 ISO 校验
        assert!(CompiledRule::parse("QQ", "").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_malformed_country_code_in_library() {
        let dir = temp_dir("bad-code");
        write(&dir, V4_FILE, "203.0.113.0,203.0.113.255,CHN\n");
        let store = GeoStore::new(dir.clone());
        let err = store.load().expect_err("三位国家码必须报错");
        assert!(format!("{err:#}").contains("两位字母"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn loads_library_that_appears_after_startup() {
        let dir = temp_dir("appears-later");
        let store = GeoStore::new(dir.clone());
        assert!(!store.needs_reload(), "库还没放进来时不应反复尝试");
        write(&dir, V4_FILE, "203.0.113.0,203.0.113.255,CN\n");
        assert!(store.needs_reload(), "库从无到有后应触发一次加载");
        store.load().unwrap();
        assert!(!store.needs_reload(), "加载完成后签名应一致");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_file_change_for_hot_reload() {
        let (store, dir) = store_with("203.0.113.0,203.0.113.255,CN\n", "");
        assert!(!store.needs_reload(), "文件没动就不该重载");
        write(
            &dir,
            V4_FILE,
            "203.0.113.0,203.0.113.255,CN\n198.51.100.0,198.51.100.255,US\n",
        );
        assert!(store.needs_reload(), "替换库后要能发现变化");
        store.load().unwrap();
        assert!(!store.needs_reload(), "重载后签名应回到一致");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn normalizes_lists() {
        assert_eq!(normalize_list("cn, us,CN").unwrap(), "CN,US");
        assert_eq!(normalize_list("").unwrap(), "");
        assert!(normalize_list("China").is_err());
    }

    #[test]
    fn country_rule_semantics() {
        let (store, dir) = store_with(
            "10.0.0.0,10.0.0.255,XK\n203.0.113.0,203.0.113.255,CN\n198.51.100.0,198.51.100.255,US\n",
            "2001:db8::,2001:db8::ffff,CN\n",
        );

        // allow+deny：deny 优先
        let rule = CompiledRule::parse("CN", "XK").unwrap();
        assert!(rule.permits("203.0.113.9".parse().unwrap(), &store));
        assert!(!rule.permits("10.0.0.1".parse().unwrap(), &store));
        // 未知公网在 allow 模式下拒绝
        assert!(!rule.permits("192.0.2.9".parse().unwrap(), &store));
        // 私网查表为空则放行
        assert!(rule.permits("192.168.1.9".parse().unwrap(), &store));

        // 只 deny：未知公开放行，命中拒绝
        let rule = CompiledRule::parse("", "XK").unwrap();
        assert!(rule.permits("192.0.2.9".parse().unwrap(), &store));
        assert!(!rule.permits("10.0.0.1".parse().unwrap(), &store));

        // 只 allow：未知公网拒绝，私网放行
        let rule = CompiledRule::parse("CN", "").unwrap();
        assert!(!rule.permits("192.0.2.9".parse().unwrap(), &store));
        assert!(rule.permits("192.168.1.9".parse().unwrap(), &store));

        // v4-mapped 归一
        assert!(rule.permits("::ffff:203.0.113.9".parse().unwrap(), &store));
        // IPv6
        assert!(rule.permits("2001:db8::1".parse().unwrap(), &store));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deny_all_fallback_closes_everything() {
        let (store, dir) = store_with("203.0.113.0,203.0.113.255,CN\n", "");
        let rule = CompiledRule::deny_all();
        assert!(!rule.permits("203.0.113.9".parse().unwrap(), &store));
        assert!(!rule.permits("192.168.1.9".parse().unwrap(), &store));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lookup_is_empty_when_library_missing() {
        let dir = temp_dir("missing");
        let store = GeoStore::new(dir.clone());
        assert!(store.load().is_err());
        assert!(!store.is_loaded());
        assert_eq!(store.lookup(IpAddr::from([203, 0, 113, 9])), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_gz(dir: &Path, name: &str, body: &str) {
        use std::io::Write as _;
        let file = std::fs::File::create(dir.join(name)).expect("创建 gz 文件");
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        encoder.write_all(body.as_bytes()).expect("写入 gz");
        encoder.finish().expect("完成 gz");
    }

    #[test]
    fn loads_gzip_library_and_hot_reloads() {
        let dir = temp_dir("gz");
        write_gz(&dir, "country-v4.csv.gz", "203.0.113.0,203.0.113.255,CN\n");
        let store = GeoStore::new(dir.clone());
        let status = store.load().expect("加载 gz 库");
        assert_eq!(status.v4_rows, 1);
        assert_eq!(status.v6_rows, 0);
        assert_eq!(
            store
                .lookup("203.0.113.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("CN".to_string())
        );

        // 行数变化才能保证 mtime/size 签名变化
        write_gz(
            &dir,
            "country-v4.csv.gz",
            "198.51.100.0,198.51.100.255,US\n198.51.101.0,198.51.101.255,DE\n",
        );
        assert!(store.needs_reload(), "替换 gz 后要能发现变化");
        store.load().expect("重载 gz 库");
        assert_eq!(
            store
                .lookup("198.51.100.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("US".to_string())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plain_csv_takes_precedence_over_gzip() {
        let dir = temp_dir("gz-preference");
        write(&dir, V4_FILE, "203.0.113.0,203.0.113.255,CN\n");
        write_gz(&dir, "country-v4.csv.gz", "203.0.113.0,203.0.113.255,US\n");
        let store = GeoStore::new(dir.clone());
        store.load().expect("加载库");
        assert_eq!(
            store
                .lookup("203.0.113.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("CN".to_string()),
            "同时存在时应优先未压缩文件，避免旧 .gz 静默覆盖"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_gzip_keeps_last_good_snapshot() {
        let dir = temp_dir("gz-corrupt");
        write_gz(&dir, "country-v4.csv.gz", "203.0.113.0,203.0.113.255,CN\n");
        let store = GeoStore::new(dir.clone());
        store.load().expect("加载 gz 库");

        std::fs::write(dir.join("country-v4.csv.gz"), b"not a gzip stream").expect("写坏文件");
        let err = store.load().expect_err("损坏的 gz 必须报错");
        assert!(!format!("{err:#}").is_empty());
        assert_eq!(
            store
                .lookup("203.0.113.9".parse().unwrap())
                .map(|c| c.to_string()),
            Some("CN".to_string()),
            "重载失败必须保留上一份可用快照"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn limited_reader_stops_oversized_stream() {
        let mut reader = LimitedReader::new(std::io::Cursor::new(vec![b'x'; 32]), 16);
        let mut sink = Vec::new();
        let err = std::io::Read::read_to_end(&mut reader, &mut sink).expect_err("超过上限必须报错");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn country_set_covers_whole_alphabet() {
        let mut set = CountrySet::default();
        assert!(set.is_empty());
        // `AA` / `ZZ` 不在 ISO 列表里（只有库文件允许这种未收录码），正好用来
        // 钉住「比特集索引覆盖整个 26×26 空间」且不越界
        let code = |text: &str| Country::parse_library(text).unwrap();
        for text in ["AA", "ZZ", "CN", "XK"] {
            set.insert(code(text));
        }
        for text in ["AA", "ZZ", "CN", "XK"] {
            assert!(set.contains(code(text)), "{text} 未落位");
        }
        assert!(!set.contains(code("US")));
        assert_eq!(set, set.union(CountrySet::default()), "并上空集不变");
        assert!(
            set.intersection(CountrySet::of(&[code("US")])).is_empty(),
            "无交集必须为空集"
        );
    }

    /// 4×4 组合矩阵：行 = 全局，列 = 隧道
    fn combos() -> Vec<(CompiledRule, CompiledRule, &'static str)> {
        let none = |text: &str| CompiledRule::parse(text, "").unwrap();
        let deny = |text: &str| CompiledRule::parse("", text).unwrap();
        let both = |allow: &str, deny_text: &str| CompiledRule::parse(allow, deny_text).unwrap();
        vec![
            (none(""), none(""), "空 × 空"),
            (none(""), deny("RU"), "空 × 仅 deny"),
            (none(""), none("US"), "空 × 仅 allow"),
            (none(""), both("US", "RU"), "空 × 两者"),
            (deny("RU"), none(""), "仅 deny × 空"),
            (deny("RU"), deny("JP"), "仅 deny × 仅 deny"),
            (deny("RU"), none("CN"), "仅 deny × 仅 allow"),
            (deny("RU"), both("CN", "JP"), "仅 deny × 两者"),
            (none("CN"), none(""), "仅 allow × 空"),
            (none("CN"), deny("JP"), "仅 allow × 仅 deny"),
            (none("CN"), none("US"), "仅 allow × 仅 allow（交集空）"),
            (none("CN"), both("CN", "JP"), "仅 allow × 两者"),
            (both("CN", "RU"), none(""), "两者 × 空"),
            (both("CN", "RU"), deny("JP"), "两者 × 仅 deny"),
            (both("CN", "RU"), none("HK"), "两者 × 仅 allow"),
            (both("CN", "RU"), both("CN", "JP"), "两者 × 两者"),
        ]
    }

    #[test]
    fn composition_is_logical_and_everywhere() {
        let samples = [
            Class::Country(Country::parse("CN").unwrap()),
            Class::Country(Country::parse("HK").unwrap()),
            Class::Country(Country::parse("US").unwrap()),
            Class::Country(Country::parse("JP").unwrap()),
            Class::Country(Country::parse("RU").unwrap()),
            // 库里可能出现 ISO 未收录的两位码，判定不得因此 panic 或越界
            Class::Country(Country::parse_library("ZZ").unwrap()),
            Class::Local,
            Class::Unknown,
        ];
        for (global, tunnel, label) in combos() {
            let composed = CompiledRule::compose(&global, &tunnel);
            for class in samples {
                assert_eq!(
                    composed.decide(class),
                    global.decide(class) && tunnel.decide(class),
                    "{label} 在 {class:?} 上偏离了「全局 ∧ 隧道」"
                );
            }
        }
    }

    #[test]
    fn empty_allow_intersection_rejects_everything() {
        // 全局只允许 CN、隧道只允许 US：交集为空，语义是「全拒」而不是「不限」
        let composed = CompiledRule::compose(
            &CompiledRule::parse("CN", "").unwrap(),
            &CompiledRule::parse("US", "").unwrap(),
        );
        assert!(!composed.is_open(), "交集为空不能退化成「未启用」");
        for class in [
            Class::Country(Country::parse("CN").unwrap()),
            Class::Country(Country::parse("US").unwrap()),
            Class::Unknown,
        ] {
            assert!(!composed.decide(class), "{class:?} 应被拒绝");
        }
        // 私网/回环不受 allow 收窄影响：本地访问不能被全局策略一起拒掉
        assert!(composed.decide(Class::Local));
        // 同为「不限」才是真未启用
        let open = CompiledRule::compose(
            &CompiledRule::parse("", "").unwrap(),
            &CompiledRule::parse("", "").unwrap(),
        );
        assert!(open.is_open());
    }

    #[test]
    fn deny_all_is_infectious() {
        let composed = CompiledRule::compose(
            &CompiledRule::deny_all(),
            &CompiledRule::parse("", "").unwrap(),
        );
        assert!(!composed.decide(Class::Local));
        assert!(!composed.is_open());
        let composed = CompiledRule::compose(
            &CompiledRule::parse("", "").unwrap(),
            &CompiledRule::deny_all(),
        );
        assert!(!composed.decide(Class::Country(Country::parse("CN").unwrap())));
    }

    #[test]
    fn composition_narrows_but_never_widens() {
        // 全局 deny RU：隧道 allow RU 也不生效
        let composed = CompiledRule::compose(
            &CompiledRule::parse("", "RU").unwrap(),
            &CompiledRule::parse("RU", "").unwrap(),
        );
        assert!(!composed.decide(Class::Country(Country::parse("RU").unwrap())));
        // 全局 allow CN：隧道放 US 无效
        let composed = CompiledRule::compose(
            &CompiledRule::parse("CN", "").unwrap(),
            &CompiledRule::parse("", "").unwrap(),
        );
        assert!(!composed.decide(Class::Country(Country::parse("US").unwrap())));
        assert!(composed.decide(Class::Country(Country::parse("CN").unwrap())));
    }

    #[test]
    fn classify_distinguishes_local_and_unknown() {
        let (store, dir) = store_with("203.0.113.0,203.0.113.255,CN\n", "");
        assert_eq!(
            store.classify("203.0.113.9".parse().unwrap()),
            Class::Country(Country::parse("CN").unwrap())
        );
        assert_eq!(store.classify("192.168.1.9".parse().unwrap()), Class::Local);
        assert_eq!(store.classify("192.0.2.9".parse().unwrap()), Class::Unknown);

        let before = store.generation();
        store.load().unwrap();
        assert_eq!(store.generation(), before + 1, "每次成功加载代际 +1");

        // 库未加载时：私网仍是 Local，公网一律 Unknown（fail-closed 依赖这个结论）
        let empty = GeoStore::new(temp_dir("no-lib"));
        assert_eq!(empty.classify("10.1.2.3".parse().unwrap()), Class::Local);
        assert_eq!(
            empty.classify("203.0.113.9".parse().unwrap()),
            Class::Unknown
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn allow_disjoint_only_flags_real_conflicts() {
        assert!(allow_disjoint("CN", "US").unwrap());
        assert!(!allow_disjoint("CN", "CN,HK").unwrap());
        assert!(!allow_disjoint("CN", "").unwrap(), "隧道不限时不算冲突");
        assert!(!allow_disjoint("", "US").unwrap(), "全局不限时不算冲突");
        assert!(
            allow_disjoint("CN", "QQ").is_err(),
            "非法码必须报错而不是静默"
        );
    }
}
