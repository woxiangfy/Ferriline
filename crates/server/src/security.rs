//! 安全策略引擎（M6）。
//!
//! 三层模型（设计文档 8.2）：`preset` 基线 → `settings` 表的 `security` 键 →
//! `clients.policy_json`（单客户端覆盖，见 [`crate::policy`]）。
//!
//! 这里只负责「取值、合并、校验、运行时计数」，执行点分散在
//! `bridge`（握手/接入）、`tunnel`（accept/流配额）、`admin`（写入校验与审计）。

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// `settings` 表中存放策略的键
pub const SECURITY_KEY: &str = "security";

/// `PATCH /api/security` 可接受的字段（未知字段直接 400）
pub const SECURITY_KEYS: [&str; 16] = [
    "preset",
    "max_clients",
    "max_tunnels_per_client",
    "max_streams_per_client",
    "max_conns_global",
    "max_conns_per_ip",
    "accept_rate_per_tunnel",
    "ip_allowlist_enabled",
    "token_ttl_days",
    "token_grace_hours",
    "enroll_ttl_hours",
    "fail_window_secs",
    "fail_threshold",
    "block_secs",
    "decoy_response",
    "probe_rate_per_min",
];

/// 校验失败的字段（管理面据此返回 422 并指出字段）
#[derive(Debug, Clone)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

impl FieldError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for FieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// 安全预设
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Strict,
    Balanced,
    Compat,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::Compat => "compat",
        }
    }

    /// 预设基线（设计文档 8.4）
    pub fn baseline(self) -> Settings {
        match self {
            Self::Strict => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 1024,
                max_conns_global: 4096,
                max_conns_per_ip: 128,
                accept_rate_per_tunnel: 200,
                ip_allowlist_enabled: true,
                token_ttl_days: 30,
                token_grace_hours: 24,
                enroll_ttl_hours: 72,
                fail_window_secs: 60,
                fail_threshold: 3,
                block_secs: 600,
                decoy_response: Decoy::Nginx404,
                probe_rate_per_min: 60,
            },
            Self::Balanced => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 4096,
                max_conns_global: 4096,
                max_conns_per_ip: 128,
                accept_rate_per_tunnel: 200,
                ip_allowlist_enabled: false,
                token_ttl_days: 0,
                token_grace_hours: 24,
                enroll_ttl_hours: 0,
                fail_window_secs: 60,
                fail_threshold: 5,
                block_secs: 600,
                decoy_response: Decoy::Nginx404,
                probe_rate_per_min: 60,
            },
            Self::Compat => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 8192,
                max_conns_global: 8192,
                max_conns_per_ip: 256,
                accept_rate_per_tunnel: 0,
                ip_allowlist_enabled: false,
                token_ttl_days: 0,
                token_grace_hours: 24,
                enroll_ttl_hours: 0,
                fail_window_secs: 60,
                fail_threshold: 10,
                block_secs: 600,
                decoy_response: Decoy::Unauthorized,
                probe_rate_per_min: 0,
            },
        }
    }

    /// 该预设下是否只允许加密承载
    pub fn requires_secure_carrier(self) -> bool {
        matches!(self, Self::Strict)
    }
}

/// 未通过鉴权时的伪装响应（设计文档 8.7）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decoy {
    /// 假的 nginx 404
    Nginx404,
    /// 直接断开
    Close,
    /// 401 Unauthorized
    Unauthorized,
}

impl Decoy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nginx404 => "nginx404",
            Self::Close => "close",
            Self::Unauthorized => "unauthorized",
        }
    }
}

/// 生效的安全参数（不含 TOML 才能改的两项）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Settings {
    pub max_clients: u32,
    pub max_tunnels_per_client: u32,
    pub max_streams_per_client: u32,
    pub max_conns_global: u32,
    pub max_conns_per_ip: u32,
    /// 每隧道每秒新建连接上限，0 = 不限
    pub accept_rate_per_tunnel: u32,
    /// true 时未配置 IP 白名单的客户端拒绝接入
    pub ip_allowlist_enabled: bool,
    /// 新建客户端未显式指定时的凭据有效期，0 = 不限
    pub token_ttl_days: u32,
    pub token_grace_hours: u32,
    /// 新建客户端未显式指定时的首次接入截止，0 = 不限
    pub enroll_ttl_hours: u32,
    pub fail_window_secs: u32,
    /// 0 = 关闭 fail2ban
    pub fail_threshold: u32,
    pub block_secs: u32,
    pub decoy_response: Decoy,
    /// 每个 IP 每分钟允许的探测（未完成鉴权的建连）次数，0 = 关闭
    pub probe_rate_per_min: u32,
}

/// 局部覆盖（DB 存的就是它的 JSON；`None` 表示沿用基线）
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Patch {
    pub preset: Option<Preset>,
    pub max_clients: Option<u32>,
    pub max_tunnels_per_client: Option<u32>,
    pub max_streams_per_client: Option<u32>,
    pub max_conns_global: Option<u32>,
    pub max_conns_per_ip: Option<u32>,
    pub accept_rate_per_tunnel: Option<u32>,
    pub ip_allowlist_enabled: Option<bool>,
    pub token_ttl_days: Option<u32>,
    pub token_grace_hours: Option<u32>,
    pub enroll_ttl_hours: Option<u32>,
    pub fail_window_secs: Option<u32>,
    pub fail_threshold: Option<u32>,
    pub block_secs: Option<u32>,
    pub decoy_response: Option<Decoy>,
    pub probe_rate_per_min: Option<u32>,
}

impl Patch {
    /// 应用到基线（字段级覆盖）
    pub fn apply_to(&self, mut settings: Settings) -> Settings {
        if let Some(value) = self.max_clients {
            settings.max_clients = value;
        }
        if let Some(value) = self.max_tunnels_per_client {
            settings.max_tunnels_per_client = value;
        }
        if let Some(value) = self.max_streams_per_client {
            settings.max_streams_per_client = value;
        }
        if let Some(value) = self.max_conns_global {
            settings.max_conns_global = value;
        }
        if let Some(value) = self.max_conns_per_ip {
            settings.max_conns_per_ip = value;
        }
        if let Some(value) = self.accept_rate_per_tunnel {
            settings.accept_rate_per_tunnel = value;
        }
        if let Some(value) = self.ip_allowlist_enabled {
            settings.ip_allowlist_enabled = value;
        }
        if let Some(value) = self.token_ttl_days {
            settings.token_ttl_days = value;
        }
        if let Some(value) = self.token_grace_hours {
            settings.token_grace_hours = value;
        }
        if let Some(value) = self.enroll_ttl_hours {
            settings.enroll_ttl_hours = value;
        }
        if let Some(value) = self.fail_window_secs {
            settings.fail_window_secs = value;
        }
        if let Some(value) = self.fail_threshold {
            settings.fail_threshold = value;
        }
        if let Some(value) = self.block_secs {
            settings.block_secs = value;
        }
        if let Some(value) = self.decoy_response {
            settings.decoy_response = value;
        }
        if let Some(value) = self.probe_rate_per_min {
            settings.probe_rate_per_min = value;
        }
        settings
    }
}

/// 生效配置（含 TOML 项，供 UI 展示「哪些改不了」）
#[derive(Debug, Clone)]
pub struct Loaded {
    pub preset: Preset,
    pub settings: Settings,
    /// 只能在 TOML 改；这里只读
    pub allow_insecure: bool,
    /// 只能在 TOML 改；这里只读
    pub allow_plaintext_token: bool,
}

impl Loaded {
    /// `GET /api/security` 的响应体
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "preset": self.preset.as_str(),
            "effective": self.settings,
            "baseline": self.preset.baseline(),
            "allow_insecure": self.allow_insecure,
            "allow_plaintext_token": self.allow_plaintext_token,
            "secure_carriers_only": self.preset.requires_secure_carrier(),
            "readonly_from_toml": [
                "allow_insecure",
                "allow_plaintext_token",
            ],
        })
    }
}

/// 数值字段的取值范围（`PATCH` 与 DB 读取共用）
fn ranges(field: &'static str) -> (u32, u32) {
    match field {
        "max_clients" => (1, 100_000),
        "max_tunnels_per_client" => (1, 65_535),
        "max_streams_per_client" => (1, 65_535),
        "max_conns_global" => (1, 1_000_000),
        "max_conns_per_ip" => (1, 65_535),
        "accept_rate_per_tunnel" => (0, 100_000),
        "token_ttl_days" => (0, 3_650),
        "token_grace_hours" => (0, 720),
        "enroll_ttl_hours" => (0, 8_760),
        "fail_window_secs" => (1, 3_600),
        "fail_threshold" => (0, 1_000),
        "block_secs" => (1, 86_400),
        "probe_rate_per_min" => (0, 100_000),
        _ => (0, u32::MAX),
    }
}

impl Settings {
    /// 数值与组合校验；返回第一个错误
    pub fn validate(&self) -> std::result::Result<(), FieldError> {
        for (field, value) in [
            ("max_clients", self.max_clients),
            ("max_tunnels_per_client", self.max_tunnels_per_client),
            ("max_streams_per_client", self.max_streams_per_client),
            ("max_conns_global", self.max_conns_global),
            ("max_conns_per_ip", self.max_conns_per_ip),
            ("accept_rate_per_tunnel", self.accept_rate_per_tunnel),
            ("token_ttl_days", self.token_ttl_days),
            ("token_grace_hours", self.token_grace_hours),
            ("enroll_ttl_hours", self.enroll_ttl_hours),
            ("fail_window_secs", self.fail_window_secs),
            ("fail_threshold", self.fail_threshold),
            ("block_secs", self.block_secs),
            ("probe_rate_per_min", self.probe_rate_per_min),
        ] {
            let (min, max) = ranges(field);
            if value < min || value > max {
                return Err(FieldError::new(
                    field,
                    format!("必须在 {min}..={max}，收到 {value}"),
                ));
            }
        }
        if self.max_conns_per_ip > self.max_conns_global {
            return Err(FieldError::new(
                "max_conns_per_ip",
                format!(
                    "不能大于 max_conns_global（{} > {}）",
                    self.max_conns_per_ip, self.max_conns_global
                ),
            ));
        }
        Ok(())
    }
}

/// `strict` 下「只能收紧不能放宽」的校验（设计文档 8.2）
///
/// 只校验本次提交显式给出的字段，避免把基线差异误判成放宽。
///
/// `preset` 必须是**合并后的生效预设**（`patch.preset` 省略时取当前值）：
/// 早先只看 `patch.preset`，于是「当前已是 strict + 只提交 `ip_allowlist_enabled=false`」
/// 会直接跳过校验，把 strict 悄悄放宽。
pub fn check_strict_tightening(
    patch: &Patch,
    preset: Preset,
) -> std::result::Result<(), FieldError> {
    if preset != Preset::Strict {
        return Ok(());
    }
    let baseline = Preset::Strict.baseline();
    if patch.ip_allowlist_enabled == Some(false) {
        return Err(FieldError::new(
            "ip_allowlist_enabled",
            "strict 下不能关闭 IP 白名单",
        ));
    }
    if let Some(value) = patch.max_streams_per_client
        && value > baseline.max_streams_per_client
    {
        return Err(FieldError::new(
            "max_streams_per_client",
            format!("strict 下不能超过基线 {}", baseline.max_streams_per_client),
        ));
    }
    if let Some(value) = patch.fail_threshold
        && value > baseline.fail_threshold
    {
        return Err(FieldError::new(
            "fail_threshold",
            format!("strict 下不能超过基线 {}", baseline.fail_threshold),
        ));
    }
    if let Some(value) = patch.token_ttl_days
        && value > baseline.token_ttl_days
    {
        return Err(FieldError::new(
            "token_ttl_days",
            format!("strict 下不能超过 {} 天", baseline.token_ttl_days),
        ));
    }
    if let Some(value) = patch.enroll_ttl_hours
        && value > baseline.enroll_ttl_hours
    {
        return Err(FieldError::new(
            "enroll_ttl_hours",
            format!("strict 下不能超过 {} 小时", baseline.enroll_ttl_hours),
        ));
    }
    if let Some(value) = patch.accept_rate_per_tunnel
        && value == 0
    {
        return Err(FieldError::new(
            "accept_rate_per_tunnel",
            "strict 下不能关闭 accept 速率限制",
        ));
    }
    if patch.probe_rate_per_min == Some(0) {
        return Err(FieldError::new(
            "probe_rate_per_min",
            "strict 下不能关闭探测限流",
        ));
    }
    Ok(())
}

/// 合并后的策略是否允许该承载（`strict` 只放行加密承载）
pub fn carrier_allowed_by_preset(preset: Preset, carrier: &str, secure: bool) -> bool {
    if !preset.requires_secure_carrier() {
        return true;
    }
    // 以静态元数据为准，其次看 DB 里管理员改过的 `secure` 标记
    secure || frl_proto::carrier::get(carrier).is_some_and(|meta| meta.secure)
}

/// 从 DB 读取策略（设置项缺失或损坏时回落到 `balanced` 基线）
pub async fn load_from_db(store: &Store) -> Result<(Preset, Settings)> {
    let raw = store.setting(SECURITY_KEY).await?;
    let patch: Patch = match raw {
        Some(text) if !text.trim().is_empty() => {
            serde_json::from_str(&text).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "安全策略 JSON 解析失败，回落到 balanced 基线");
                Patch::default()
            })
        }
        _ => Patch::default(),
    };
    let preset = patch.preset.unwrap_or(Preset::Balanced);
    let settings = patch.apply_to(preset.baseline());
    // DB 里的值可能被手工改坏；范围外的字段回落基线，而不是让服务端起不来
    let settings = if settings.validate().is_err() {
        tracing::warn!("安全策略存在越界字段，已回落到预设基线");
        preset.baseline()
    } else {
        settings
    };
    Ok((preset, settings))
}

/// 运行时策略持有者：读多写少，热更新时整体替换
pub struct Security {
    loaded: RwLock<Arc<Loaded>>,
    abuse: AbuseGuard,
    /// 因封禁而拒绝的连接数
    blocked_conns: AtomicU64,
    /// 因探测限流而拒绝的连接数
    probe_limited: AtomicU64,
}

impl Security {
    pub fn new(preset: Preset, settings: Settings, allow_insecure: bool, plaintext: bool) -> Self {
        Self {
            loaded: RwLock::new(Arc::new(Loaded {
                preset,
                settings,
                allow_insecure,
                allow_plaintext_token: plaintext,
            })),
            abuse: AbuseGuard::new(),
            blocked_conns: AtomicU64::new(0),
            probe_limited: AtomicU64::new(0),
        }
    }

    pub async fn load(store: &Store, allow_insecure: bool, plaintext: bool) -> Result<Self> {
        let (preset, settings) = load_from_db(store).await?;
        Ok(Self::new(preset, settings, allow_insecure, plaintext))
    }

    /// 当前生效配置（克隆 Arc，热路径无锁竞争）
    pub fn current(&self) -> Arc<Loaded> {
        Arc::clone(&self.loaded.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// 从 DB 重新装载（`PATCH /api/security` 之后调用）
    ///
    /// 同时清空 fail2ban 状态：管理员刚改完策略，旧封禁不应继续拦住合法客户端
    /// （否则「刚修好策略却要等 10 分钟」）。
    pub async fn reload(&self, store: &Store) -> Result<Arc<Loaded>> {
        let (preset, settings) = load_from_db(store).await?;
        let old = self.current();
        let next = Arc::new(Loaded {
            preset,
            settings,
            allow_insecure: old.allow_insecure,
            allow_plaintext_token: old.allow_plaintext_token,
        });
        *self.loaded.write().unwrap_or_else(|err| err.into_inner()) = Arc::clone(&next);
        self.abuse.clear();
        Ok(next)
    }

    pub fn abuse(&self) -> &AbuseGuard {
        &self.abuse
    }

    pub fn note_blocked_conn(&self) {
        self.blocked_conns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_probe_limited(&self) {
        self.probe_limited.fetch_add(1, Ordering::Relaxed);
    }

    pub fn blocked_conns(&self) -> u64 {
        self.blocked_conns.load(Ordering::Relaxed)
    }

    pub fn probe_limited(&self) -> u64 {
        self.probe_limited.load(Ordering::Relaxed)
    }

    /// 已封禁的 IP 数量（指标用）
    pub fn blocked_ips(&self) -> usize {
        self.abuse.blocked_count()
    }
}

/// fail2ban 与探测限流
#[derive(Debug)]
pub struct AbuseGuard {
    inner: Mutex<HashMap<IpAddr, Window>>,
}

#[derive(Debug, Default)]
struct Window {
    /// 鉴权失败的时间点
    fails: VecDeque<Instant>,
    /// 探测请求（未完成鉴权的建连）时间点
    probes: VecDeque<Instant>,
    /// 封禁截止时间
    blocked_until: Option<Instant>,
}

impl AbuseGuard {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Window>> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// 是否处于封禁期
    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        let mut map = self.lock();
        let Some(window) = map.get_mut(&ip) else {
            return false;
        };
        match window.blocked_until {
            Some(until) if until > Instant::now() => true,
            Some(_) => {
                window.blocked_until = None;
                false
            }
            None => false,
        }
    }

    /// 记一次鉴权失败；返回「本次是否刚刚触发封禁」
    pub fn record_failure(&self, ip: IpAddr, settings: &Settings) -> bool {
        if settings.fail_threshold == 0 {
            return false;
        }
        let now = Instant::now();
        let window_span = Duration::from_secs(settings.fail_window_secs as u64);
        let mut map = self.lock();
        let window = map.entry(ip).or_default();
        while window
            .fails
            .front()
            .is_some_and(|at| now.duration_since(*at) > window_span)
        {
            window.fails.pop_front();
        }
        window.fails.push_back(now);
        if window.fails.len() >= settings.fail_threshold as usize {
            window.fails.clear();
            window.blocked_until = Some(now + Duration::from_secs(settings.block_secs as u64));
            return true;
        }
        false
    }

    /// 探测限流：返回 false 表示本次建连应被拒绝
    pub fn allow_probe(&self, ip: IpAddr, settings: &Settings) -> bool {
        if settings.probe_rate_per_min == 0 {
            return true;
        }
        let now = Instant::now();
        let span = Duration::from_secs(60);
        let mut map = self.lock();
        let window = map.entry(ip).or_default();
        while window
            .probes
            .front()
            .is_some_and(|at| now.duration_since(*at) > span)
        {
            window.probes.pop_front();
        }
        if window.probes.len() >= settings.probe_rate_per_min as usize {
            return false;
        }
        window.probes.push_back(now);
        true
    }

    /// 清掉过期状态，避免长期运行时 HashMap 无限增长
    pub fn prune(&self, settings: &Settings) {
        let now = Instant::now();
        let span = Duration::from_secs(settings.fail_window_secs.max(60) as u64);
        let mut map = self.lock();
        map.retain(|_, window| {
            let blocked = window.blocked_until.is_some_and(|until| until > now);
            let recent_fails = window
                .fails
                .iter()
                .any(|at| now.duration_since(*at) <= span);
            let recent_probes = window
                .probes
                .iter()
                .any(|at| now.duration_since(*at) <= Duration::from_secs(60));
            blocked || recent_fails || recent_probes
        });
    }

    /// 已封禁 IP 数
    pub fn blocked_count(&self) -> usize {
        let now = Instant::now();
        let map = self.lock();
        map.values()
            .filter(|window| window.blocked_until.is_some_and(|until| until > now))
            .count()
    }

    /// 清空全部状态（策略热更新后调用）
    pub fn clear(&self) {
        self.lock().clear();
    }
}

impl Default for AbuseGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_baselines_are_valid() {
        for preset in [Preset::Strict, Preset::Balanced, Preset::Compat] {
            preset.baseline().validate().unwrap();
        }
    }

    #[test]
    fn patch_overrides_only_given_fields() {
        let patch: Patch = serde_json::from_str(r#"{"max_streams_per_client":128}"#).unwrap();
        let settings = patch.apply_to(Preset::Balanced.baseline());
        assert_eq!(settings.max_streams_per_client, 128);
        // 未给出的字段保持基线
        assert_eq!(
            settings.max_conns_per_ip,
            Preset::Balanced.baseline().max_conns_per_ip
        );
    }

    #[test]
    fn strict_rejects_loosening() {
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","max_streams_per_client":99999}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());

        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","ip_allowlist_enabled":false}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());

        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","max_streams_per_client":512}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_ok());
    }

    /// 省略 `preset` 时必须按「当前生效预设立 strict」校验，不能借此放宽
    #[test]
    fn strict_scope_applies_when_preset_omitted() {
        let patch: Patch = serde_json::from_str(r#"{"ip_allowlist_enabled":false}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        // 同一份 patch 在非 strict 下允许
        assert!(check_strict_tightening(&patch, Preset::Balanced).is_ok());
    }

    #[test]
    fn strict_only_allows_secure_carriers() {
        assert!(!carrier_allowed_by_preset(Preset::Strict, "tcp", false));
        assert!(!carrier_allowed_by_preset(Preset::Strict, "ws", false));
        assert!(carrier_allowed_by_preset(Preset::Strict, "tls", true));
        assert!(carrier_allowed_by_preset(Preset::Strict, "quic", false));
        assert!(carrier_allowed_by_preset(Preset::Balanced, "tcp", false));
    }

    #[test]
    fn out_of_range_settings_are_rejected() {
        let mut settings = Preset::Balanced.baseline();
        settings.max_conns_per_ip = 99_999;
        assert!(settings.validate().is_err());
        settings.max_conns_per_ip = 64;
        settings.max_conns_global = 32;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn fail2ban_blocks_after_threshold() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.fail_threshold = 3;
        settings.block_secs = 600;
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        assert!(!guard.record_failure(ip, &settings));
        assert!(!guard.record_failure(ip, &settings));
        assert!(guard.record_failure(ip, &settings), "第 3 次应触发封禁");
        assert!(guard.is_blocked(ip));
        assert_eq!(guard.blocked_count(), 1);
        // 其它 IP 不受影响
        let other: IpAddr = "203.0.113.10".parse().unwrap();
        assert!(!guard.is_blocked(other));
    }

    #[test]
    fn fail2ban_can_be_disabled() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.fail_threshold = 0;
        let ip: IpAddr = "203.0.113.11".parse().unwrap();
        for _ in 0..10 {
            assert!(!guard.record_failure(ip, &settings));
        }
        assert!(!guard.is_blocked(ip));
    }

    #[test]
    fn probe_limit_is_per_ip() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.probe_rate_per_min = 2;
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        assert!(guard.allow_probe(ip, &settings));
        assert!(guard.allow_probe(ip, &settings));
        assert!(!guard.allow_probe(ip, &settings));
        let other: IpAddr = "198.51.100.2".parse().unwrap();
        assert!(guard.allow_probe(other, &settings));
    }
}
