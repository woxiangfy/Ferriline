//! 单客户端准入策略（`clients.policy_json`）。
//!
//! 与 [`crate::tunnel::SourcePolicy`]（隧道来源策略：CIDR / 国家 / 限速 / PROXY 注入）
//! 是两件事：这份决定「哪个客户端能接入、能用什么承载与隧道类型」，那份决定
//! 「一条隧道放不放行某个来源地址」。
//!
//! 字段见设计文档 8.3；三层合并的最内层，只能比全局策略更严。
//!
//! 解析失败**不得**回退到「全放行」：那会把配置笔误变成安全降级。
//! 调用方必须把解析错误当成拒绝接入处理。

use serde::{Deserialize, Serialize};

use crate::security::{Preset, Settings};

/// 默认会话并发流上限（全局策略给不出更低值时兜底）
pub const DEFAULT_MAX_STREAMS: u32 = 4096;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct ClientPolicy {
    /// 允许的承载；空数组表示不限制
    pub allowed_carriers: Vec<String>,
    /// 允许的隧道类型；空数组表示不限制
    pub allowed_kinds: Vec<String>,
    /// IP 白名单（CIDR 或单个 IP）
    pub ip_allowlist: Vec<String>,
    /// 并发流上限（0 表示沿用全局值）
    pub max_streams: u32,
    /// 目标白名单（客户端侧强制执行；空 = 不限制）
    pub target_allowlist: Vec<String>,
}

impl ClientPolicy {
    /// 解析策略；未知字段忽略（便于新 UI 写新字段时不打挂旧服务端），
    /// 但 JSON 结构错误必须由调用方拒绝接入。
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// 序列化回库
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// 生效的并发流上限：客户端覆盖优先，其次全局值
    pub fn effective_max_streams(&self, global: u32) -> u32 {
        let global = if global == 0 {
            DEFAULT_MAX_STREAMS
        } else {
            global
        };
        if self.max_streams > 0 {
            self.max_streams.min(global)
        } else {
            global
        }
    }

    /// 承载是否被允许
    pub fn carrier_allowed(&self, carrier: &str) -> bool {
        self.allowed_carriers.is_empty() || self.allowed_carriers.iter().any(|item| item == carrier)
    }

    /// 隧道类型是否被允许
    pub fn kind_allowed(&self, kind: &str) -> bool {
        self.allowed_kinds.is_empty() || self.allowed_kinds.iter().any(|item| item == kind)
    }

    /// 校验字段取值与规则格式（管理面写入前调用）
    pub fn validate(&self) -> Result<(), String> {
        for carrier in &self.allowed_carriers {
            // 方式名只有 `frl_proto::carrier::CARRIERS` 一个来源，这里不再重复一份名单
            if !frl_proto::carrier::is_known(carrier) {
                return Err(format!("未知承载: {carrier}"));
            }
        }
        for kind in &self.allowed_kinds {
            if !frl_proto::stream::is_tunnel_kind(kind.as_str()) {
                return Err(format!("未知隧道类型: {kind}（可选 tcp/udp）"));
            }
        }
        if self.max_streams > 65_535 {
            return Err("max_streams 不能超过 65535".to_string());
        }
        for rule in &self.ip_allowlist {
            frl_proto::rule::IpNet::parse(rule)?;
        }
        for rule in &self.target_allowlist {
            frl_proto::rule::TargetRule::parse(rule)?;
        }
        Ok(())
    }

    /// `strict` 下只能收紧不能放宽（设计文档 8.2）
    pub fn check_tighten(&self, preset: Preset, settings: &Settings) -> Result<(), String> {
        if preset != Preset::Strict {
            return Ok(());
        }
        if self.max_streams > 0 && self.max_streams > settings.max_streams_per_client {
            return Err(format!(
                "max_streams 不能超过全局上限 {}",
                settings.max_streams_per_client
            ));
        }
        for carrier in &self.allowed_carriers {
            // strict 只放行加密承载；明文承载在握手阶段也会被拒，这里提前拦住。
            // 是否加密以静态元数据为准，不在这里另列一份明文名单
            if !frl_proto::carrier::get(carrier).is_some_and(|meta| meta.secure) {
                return Err(format!("strict 下不能允许明文承载 {carrier}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_allow_everything() {
        let policy = ClientPolicy::parse("{}").unwrap();
        assert!(policy.carrier_allowed("tcp"));
        assert!(policy.kind_allowed("udp"));
        assert_eq!(policy.effective_max_streams(4096), 4096);
    }

    #[test]
    fn restrict_carriers_and_kinds() {
        let policy = ClientPolicy::parse(
            r#"{"allowed_carriers":["tls"],"allowed_kinds":["tcp"],"max_streams":128}"#,
        )
        .unwrap();
        assert!(policy.carrier_allowed("tls"));
        assert!(!policy.carrier_allowed("tcp"));
        assert!(policy.kind_allowed("tcp"));
        assert!(!policy.kind_allowed("udp"));
        assert_eq!(policy.effective_max_streams(4096), 128);
    }

    #[test]
    fn client_max_streams_capped_by_global() {
        let policy = ClientPolicy::parse(r#"{"max_streams":9999}"#).unwrap();
        assert_eq!(policy.effective_max_streams(512), 512);
        assert_eq!(policy.effective_max_streams(0), DEFAULT_MAX_STREAMS);
    }

    #[test]
    fn invalid_json_is_error_not_fallback() {
        assert!(ClientPolicy::parse("not-json").is_err());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // 新版本 UI 写入的新字段不应让旧服务端拒绝整个策略
        let policy =
            ClientPolicy::parse(r#"{"allowed_carriers":["tls"],"future_field":true}"#).unwrap();
        assert!(policy.carrier_allowed("tls"));
        assert!(!policy.carrier_allowed("tcp"));
    }

    #[test]
    fn validate_rejects_bad_rules() {
        let policy = ClientPolicy::parse(r#"{"ip_allowlist":["10.0.0.0/99"]}"#).unwrap();
        assert!(policy.validate().is_err());

        let policy = ClientPolicy::parse(r#"{"target_allowlist":["10.0.0.1:0"]}"#).unwrap();
        assert!(policy.validate().is_err());

        let policy = ClientPolicy::parse(
            r#"{"ip_allowlist":["10.0.0.0/8"],"target_allowlist":["127.0.0.1:22"]}"#,
        )
        .unwrap();
        assert!(policy.validate().is_ok());
    }

    #[test]
    fn strict_cannot_loosen() {
        let settings = Preset::Strict.baseline();
        let policy = ClientPolicy::parse(r#"{"max_streams":99999}"#).unwrap();
        assert!(policy.check_tighten(Preset::Strict, &settings).is_err());

        let policy = ClientPolicy::parse(r#"{"allowed_carriers":["tcp"]}"#).unwrap();
        assert!(policy.check_tighten(Preset::Strict, &settings).is_err());

        let policy =
            ClientPolicy::parse(r#"{"allowed_carriers":["tls"],"max_streams":64}"#).unwrap();
        assert!(policy.check_tighten(Preset::Strict, &settings).is_ok());
    }

    #[test]
    fn roundtrip_json() {
        let policy =
            ClientPolicy::parse(r#"{"allowed_kinds":["tcp"],"target_allowlist":["10.0.0.0/8"]}"#)
                .unwrap();
        let back = ClientPolicy::parse(&policy.to_json()).unwrap();
        assert_eq!(back.allowed_kinds, vec!["tcp".to_string()]);
        assert_eq!(back.target_allowlist, vec!["10.0.0.0/8".to_string()]);
    }
}
