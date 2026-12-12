//! 安全策略引擎（M6）。
//!
//! 三层模型（设计文档 8.2）：`preset` 基线 → `settings` 表的 `security` 键 →
//! `clients.policy_json`（单客户端覆盖，见 [`crate::client_policy`]）。
//!
//! 这里只负责「取值、合并、校验、运行时计数」，执行点分散在
//! `bridge`（握手/接入）、`tunnel`（accept/流配额）、`admin`（写入校验与审计）。
//!
//! fail2ban 与探测限流的状态机在子模块 [`abuse`]：它是「按 IP 累积的计数与封禁窗口」，
//! 与策略取值无关，单独成文件才不会让策略表被几百行滑动窗口逻辑埋掉。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::Store;

mod abuse;

pub use abuse::AbuseGuard;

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

    /// 合并一份新提交的覆盖：`None` 表示沿用旧值
    ///
    /// 鉴权/策略校验必须针对「合并后的生效值」。抽成类型化合并而不是在 handler 里
    /// 走 JSON Value，是为了让合并结果可以被单测直接钉住。
    pub fn merge_from(&mut self, incoming: &Patch) {
        macro_rules! take {
            ($($field:ident),+ $(,)?) => {
                $(if let Some(value) = incoming.$field {
                    self.$field = Some(value);
                })+
            };
        }
        take!(
            preset,
            max_clients,
            max_tunnels_per_client,
            max_streams_per_client,
            max_conns_global,
            max_conns_per_ip,
            accept_rate_per_tunnel,
            ip_allowlist_enabled,
            token_ttl_days,
            token_grace_hours,
            enroll_ttl_hours,
            fail_window_secs,
            fail_threshold,
            block_secs,
            decoy_response,
            probe_rate_per_min,
        );
    }

    /// 清除单个覆盖项，让它回落到预设基线
    ///
    /// 返回 `false` 表示这个键不可清除（未知键或 `preset` 本身）。
    /// 「恢复继承」必须能真的删掉覆盖值：只把值改成与当前基线相同，
    /// 会在下次切换预设时继续把旧值钉住，正是管理面最容易误判的地方。
    pub fn clear(&mut self, key: &str) -> bool {
        macro_rules! clear {
            ($($field:ident),+ $(,)?) => {
                match key {
                    $(stringify!($field) => { self.$field = None; true })+
                    _ => false,
                }
            };
        }
        clear!(
            max_clients,
            max_tunnels_per_client,
            max_streams_per_client,
            max_conns_global,
            max_conns_per_ip,
            accept_rate_per_tunnel,
            ip_allowlist_enabled,
            token_ttl_days,
            token_grace_hours,
            enroll_ttl_hours,
            fail_window_secs,
            fail_threshold,
            block_secs,
            decoy_response,
            probe_rate_per_min,
        )
    }
}

/// 生效配置（含 TOML 项，供 UI 展示「哪些改不了」）
#[derive(Debug, Clone)]
pub struct Loaded {
    pub preset: Preset,
    pub settings: Settings,
    /// 显式覆盖项（`None` 表示该项继承预设基线）
    pub overrides: Patch,
    /// 只能在 TOML 改；这里只读
    pub allow_insecure: bool,
    /// 只能在 TOML 改；这里只读
    pub allow_plaintext_token: bool,
}

impl Loaded {
    /// `GET /api/security` 的响应体
    pub fn to_json(&self) -> serde_json::Value {
        // 只回非空覆盖项：16 个字段里通常只有一两个被改过，
        // 把 null 也发出去会让 UI 分不清「没改」和「显式清空」。
        let mut overrides = serde_json::to_value(&self.overrides).unwrap_or(Value::Null);
        if let Some(map) = overrides.as_object_mut() {
            map.retain(|key, value| key != "preset" && !value.is_null());
        }
        serde_json::json!({
            "preset": self.preset.as_str(),
            "effective": self.settings,
            "baseline": self.preset.baseline(),
            // 三档基线全给：管理面要能在切换前预览「切到 strict 后哪些值会变」
            "presets": {
                Preset::Strict.as_str(): Preset::Strict.baseline(),
                Preset::Balanced.as_str(): Preset::Balanced.baseline(),
                Preset::Compat.as_str(): Preset::Compat.baseline(),
            },
            "overrides": overrides,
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
        && (value == 0 || value > baseline.fail_threshold)
    {
        return Err(FieldError::new(
            "fail_threshold",
            format!(
                "strict 下不能关闭，且不能超过基线 {}",
                baseline.fail_threshold
            ),
        ));
    }
    // 0 表示「不设有效期 / 不设首次接入截止」，在 strict 下比基线更宽松
    if let Some(value) = patch.token_ttl_days
        && (value == 0 || value > baseline.token_ttl_days)
    {
        return Err(FieldError::new(
            "token_ttl_days",
            format!("strict 下必须为 1..={} 天", baseline.token_ttl_days),
        ));
    }
    if let Some(value) = patch.enroll_ttl_hours
        && (value == 0 || value > baseline.enroll_ttl_hours)
    {
        return Err(FieldError::new(
            "enroll_ttl_hours",
            format!("strict 下必须为 1..={} 小时", baseline.enroll_ttl_hours),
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

/// 合并后的策略是否允许该承载（`strict` 只放行真正加密的通道）
///
/// `secure` 是这条通道**实际**是否经过 TLS（由承载协商给出），不按方式名推断：
/// 明文 HTTP Upgrade 与加密 `httpupgrade` 同名，按名字判断会放行明文连接。
pub fn carrier_allowed_by_preset(preset: Preset, secure: bool) -> bool {
    !preset.requires_secure_carrier() || secure
}

/// 从 DB 读取策略（设置项缺失或损坏时回落到 `balanced` 基线）
///
/// 一并返回**显式覆盖项**（`Patch`）：管理面要用它区分「继承基线」与「显式写死」，
/// 否则「预设切换后为什么这项没变」只能靠猜。
pub async fn load_from_db(store: &Store) -> Result<(Preset, Settings, Patch)> {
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
    Ok((preset, settings, patch))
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
    pub fn new(
        preset: Preset,
        settings: Settings,
        overrides: Patch,
        allow_insecure: bool,
        plaintext: bool,
    ) -> Self {
        Self {
            loaded: RwLock::new(Arc::new(Loaded {
                preset,
                settings,
                overrides,
                allow_insecure,
                allow_plaintext_token: plaintext,
            })),
            abuse: AbuseGuard::new(),
            blocked_conns: AtomicU64::new(0),
            probe_limited: AtomicU64::new(0),
        }
    }

    pub async fn load(store: &Store, allow_insecure: bool, plaintext: bool) -> Result<Self> {
        let (preset, settings, overrides) = load_from_db(store).await?;
        Ok(Self::new(
            preset,
            settings,
            overrides,
            allow_insecure,
            plaintext,
        ))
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
        let (preset, settings, overrides) = load_from_db(store).await?;
        let old = self.current();
        let next = Arc::new(Loaded {
            preset,
            settings,
            overrides,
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
    fn clear_drops_override_back_to_baseline() {
        let mut patch: Patch =
            serde_json::from_str(r#"{"preset":"balanced","max_clients":12,"fail_threshold":9}"#)
                .unwrap();
        assert!(patch.clear("max_clients"));
        assert_eq!(patch.max_clients, None);
        // 未清除的项保持原值
        assert_eq!(patch.fail_threshold, Some(9));
        // preset 与未知键不可清除
        assert!(!patch.clear("preset"));
        assert!(!patch.clear("nope"));
        // 清空后应用基线：max_clients 回到 balanced 的值
        let settings = patch.apply_to(Preset::Balanced.baseline());
        assert_eq!(
            settings.max_clients,
            Preset::Balanced.baseline().max_clients
        );
    }

    #[test]
    fn api_payload_exposes_overrides_and_all_presets() {
        let patch = Patch {
            max_conns_per_ip: Some(9),
            ..Patch::default()
        };
        let loaded = Loaded {
            preset: Preset::Compat,
            settings: patch.apply_to(Preset::Compat.baseline()),
            overrides: patch,
            allow_insecure: false,
            allow_plaintext_token: false,
        };
        let json = loaded.to_json();
        // 覆盖项只带真正改过的那一个字段（不含 null / preset）
        assert_eq!(json["overrides"]["max_conns_per_ip"], 9);
        assert!(json["overrides"].get("max_clients").is_none());
        assert!(json["overrides"].get("preset").is_none());
        // 三档基线齐备，UI 才能做切换预览
        for preset in ["strict", "balanced", "compat"] {
            assert!(
                json["presets"][preset]["max_streams_per_client"].is_number(),
                "缺少预设 {preset} 的基线"
            );
        }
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

        // 0 表示「不设上限 / 不设有效期」，在 strict 下属于放宽
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","fail_threshold":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","token_ttl_days":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","enroll_ttl_hours":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
    }

    /// 省略 `preset` 时必须按「当前生效预设立 strict」校验，不能借此放宽
    #[test]
    fn strict_scope_applies_when_preset_omitted() {
        let patch: Patch = serde_json::from_str(r#"{"ip_allowlist_enabled":false}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        // 同一份 patch 在非 strict 下允许
        assert!(check_strict_tightening(&patch, Preset::Balanced).is_ok());
    }

    /// 回归：strict 校验必须针对「合并后的生效值」。
    ///
    /// 早先只校验本次提交的 patch，库里已有的放宽值（如 `ip_allowlist_enabled=false`）
    /// 在切换 strict 后会继续生效，等于用 `{"preset":"strict"}` 绕过了收紧校验。
    #[test]
    fn strict_checks_the_merged_effective_patch() {
        let stored: Patch =
            serde_json::from_str(r#"{"max_streams_per_client":8192,"ip_allowlist_enabled":false}"#)
                .unwrap();
        let incoming: Patch = serde_json::from_str(r#"{"preset":"strict"}"#).unwrap();
        let mut merged = stored.clone();
        merged.merge_from(&incoming);
        merged.preset = Some(Preset::Strict);
        assert!(
            check_strict_tightening(&merged, Preset::Strict).is_err(),
            "切换 strict 时，历史放宽值必须被拦下"
        );

        // 在同一次提交里显式收紧后应放行
        let incoming: Patch = serde_json::from_str(
            r#"{"preset":"strict","max_streams_per_client":512,"ip_allowlist_enabled":true}"#,
        )
        .unwrap();
        let mut merged = stored;
        merged.merge_from(&incoming);
        merged.preset = Some(Preset::Strict);
        assert!(check_strict_tightening(&merged, Preset::Strict).is_ok());
    }

    #[test]
    fn strict_only_allows_secure_carriers() {
        // 参数是「通道实际是否加密」，与方式名无关：明文 httpupgrade 与加密同名
        assert!(!carrier_allowed_by_preset(Preset::Strict, false));
        assert!(carrier_allowed_by_preset(Preset::Strict, true));
        assert!(carrier_allowed_by_preset(Preset::Balanced, false));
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
}
