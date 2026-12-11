//! 数据面来源国家黑白名单：本地 DB-IP Lite CSV 加载、区间匹配与热重载。
//!
//! 设计见 `docs/implementation-plan/11-geo-ip-acl.md`。这里只做三件事：
//! 1. 把 `country-v4.csv` / `country-v6.csv` 解析成有序区间表；
//! 2. 按归一化后的来源 IP 做二分查找；
//! 3. 维护「最近一份可用快照」与健康状态，供执行点、指标和 CLI 使用。
//!
//! 不联网、不自动下载、不引入新依赖。

use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

/// 单个文件上限；DB-IP Country Lite 远小于此值
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 两个文件合计的行数上限，防止误放超大文件把内存打满
const MAX_ROWS: usize = 5_000_000;
/// 单个隧道的国家名单上限
const MAX_COUNTRIES: usize = 250;
/// 库文件超过这个年龄就在 UI/指标上告警（不阻断）
pub const STALE_AFTER_SECS: i64 = 90 * 24 * 3600;

const V4_FILE: &str = "country-v4.csv";
const V6_FILE: &str = "country-v6.csv";

/// ISO 3166-1 alpha-2（含 `XK`），必须保持字典序以支持二分查找
static ISO_ALPHA2: &[&str] = &[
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

/// 单条隧道的国家规则；`deny` 优先，`allow` 为空表示不限
#[derive(Debug, Clone)]
pub struct CountryRule {
    allow: Vec<Country>,
    deny: Vec<Country>,
    open: bool,
    deny_all: bool,
}

impl CountryRule {
    pub fn parse(allow: &str, deny: &str) -> Result<Self> {
        let allow = parse_list(allow)?;
        let deny = parse_list(deny)?;
        Ok(Self {
            open: allow.is_empty() && deny.is_empty(),
            deny_all: false,
            allow,
            deny,
        })
    }

    /// 规则解析失败时的兜底：拒绝一切
    pub fn deny_all() -> Self {
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
            open: false,
            deny_all: true,
        }
    }

    /// 判定来源地址：
    ///
    /// - `deny` 命中即拒绝；
    /// - `allow` 为空放行；
    /// - 查表为空时：私网/回环等特殊地址放行，未知公网在 allow 模式下拒绝。
    pub fn permits(&self, ip: IpAddr, geo: &GeoStore) -> bool {
        if self.deny_all {
            return false;
        }
        if self.open {
            return true;
        }
        let country = geo.lookup(ip);
        if let Some(country) = country
            && self.deny.contains(&country)
        {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        match country {
            Some(country) => self.allow.contains(&country),
            None => is_local_or_special(ip),
        }
    }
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
        let v4_path = dir.join(V4_FILE);
        let v6_path = dir.join(V6_FILE);
        let mut present = false;
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        let mut source_bytes = 0u64;
        let mut max_mtime_ms = 0i64;

        if v4_path.exists() {
            present = true;
            let (mtime, size) = file_stamp(&v4_path)?;
            source_bytes += size;
            max_mtime_ms = max_mtime_ms.max(mtime);
            v4 = parse_v4(&v4_path)?;
        }
        if v6_path.exists() {
            present = true;
            let (mtime, size) = file_stamp(&v6_path)?;
            source_bytes += size;
            max_mtime_ms = max_mtime_ms.max(mtime);
            v6 = parse_v6(&v6_path)?;
        }
        if !present {
            bail!(
                "缺少 GeoIP 库文件：{} 或 {}（目录 {}）",
                V4_FILE,
                V6_FILE,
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

fn parse_v4(path: &Path) -> Result<Vec<(u32, u32, Country)>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("打开 GeoIP 文件失败: {}", path.display()))?;
    let mut rows = Vec::new();
    let mut first_data = true;
    for (index, line) in BufReader::new(file).lines().enumerate() {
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
    let file = std::fs::File::open(path)
        .with_context(|| format!("打开 GeoIP 文件失败: {}", path.display()))?;
    let mut rows = Vec::new();
    let mut first_data = true;
    for (index, line) in BufReader::new(file).lines().enumerate() {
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

    pub fn lookup(&self, ip: IpAddr) -> Option<Country> {
        // 锁中毒也继续用最后一份快照：deny 模式下返回 `None` 等于静默放行，不能这么失效
        let index = {
            let state = self.state.read().unwrap_or_else(|err| err.into_inner());
            state.index.clone()?
        };
        index.lookup(ip)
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
    /// 未加载过时返回 `false`：能力默认关闭，不主动替用户加载库。
    pub fn needs_reload(&self) -> bool {
        let Ok(state) = self.state.read() else {
            return false;
        };
        let Some(index) = state.index.as_ref() else {
            return false;
        };
        index.source_stamp != source_stamp(&self.dir)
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
    for name in [V4_FILE, V6_FILE] {
        let Ok(meta) = std::fs::metadata(dir.join(name)) else {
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
        assert!(CountryRule::parse("QQ", "").is_err());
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
        let rule = CountryRule::parse("CN", "XK").unwrap();
        assert!(rule.permits("203.0.113.9".parse().unwrap(), &store));
        assert!(!rule.permits("10.0.0.1".parse().unwrap(), &store));
        // 未知公网在 allow 模式下拒绝
        assert!(!rule.permits("192.0.2.9".parse().unwrap(), &store));
        // 私网查表为空则放行
        assert!(rule.permits("192.168.1.9".parse().unwrap(), &store));

        // 只 deny：未知公开放行，命中拒绝
        let rule = CountryRule::parse("", "XK").unwrap();
        assert!(rule.permits("192.0.2.9".parse().unwrap(), &store));
        assert!(!rule.permits("10.0.0.1".parse().unwrap(), &store));

        // 只 allow：未知公网拒绝，私网放行
        let rule = CountryRule::parse("CN", "").unwrap();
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
        let rule = CountryRule::deny_all();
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
}
