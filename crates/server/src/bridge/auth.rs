//! 握手鉴权：协议版本闸门 + `Hello` 阶段校验。
//!
//! 这里只回答「这个客户端能不能接入」，不碰会话生命周期：拒绝时返回 [`Rejected`]，
//! 由 [`super::session`] 负责回 Error 帧、累计 fail2ban 与收尾。

use std::net::IpAddr;

use anyhow::Result;
use frl_proto::msg::{ErrorCode, Hello, Reason};
use frl_proto::{PROTO_VER, PROTO_VER_MIN};

use crate::client_policy::ClientPolicy;
use crate::security;
use crate::store::{ClientRow, now_ms};

/// 鉴权结果
pub(super) struct Rejected {
    pub(super) code: ErrorCode,
    pub(super) reason: Option<Reason>,
    pub(super) message: String,
    /// 是否计入 fail2ban。只有「token 查不到」为 true；有身份但被策略拒绝的都不算，
    /// 否则合法客户端（及其 NAT 邻居）会被封在 accept 阶段，连 Error 帧都收不到。
    pub(super) count_failure: bool,
}

fn reject(code: ErrorCode, reason: Option<Reason>, message: &str) -> Rejected {
    Rejected {
        code,
        reason,
        message: message.to_string(),
        count_failure: false,
    }
}

/// 凭据无效：唯一计入 fail2ban 的拒绝
fn reject_credential(message: &str) -> Rejected {
    Rejected {
        code: ErrorCode::Unauthorized,
        reason: None,
        message: message.to_string(),
        count_failure: true,
    }
}

/// 鉴权依赖（从 `BridgeCtx` 拆出，不持有会话状态，便于单测）
pub(super) struct AuthDeps<'a> {
    pub(super) store: &'a crate::store::Store,
    pub(super) security: &'a security::Security,
    pub(super) allow_plaintext_token: bool,
}

/// 协议版本闸门：兼容窗口内放行（旧版本额外告警），窗口外拒绝
///
/// 抽成独立函数是为了能被单测直接钉住——这条判断决定「滚动升级会不会全量断连」，
/// 属于最不该靠人工回归验证的一类逻辑。
fn proto_gate(hello: &Hello) -> Result<(), Rejected> {
    if !frl_proto::proto_compatible(hello.proto_ver) {
        crate::metrics::proto_reject_inc();
        return Err(reject(
            ErrorCode::ProtocolMismatch,
            None,
            &format!(
                "协议版本不兼容：服务端 {PROTO_VER}（可接受 {PROTO_VER_MIN}..={PROTO_VER}），\
                 客户端 {}；请升级客户端到同一大版本",
                hello.proto_ver
            ),
        ));
    }
    if frl_proto::proto_deprecated(hello.proto_ver) {
        // 能连上但不是当前版本：滚动升级期间属正常，用于提示「该升了」
        crate::metrics::proto_legacy_inc();
        tracing::warn!(
            client_ver = hello.proto_ver,
            server_ver = PROTO_VER,
            name = hello.name.as_deref().unwrap_or("-"),
            "客户端使用旧协议版本接入，功能可能受限，请安排升级"
        );
    }
    Ok(())
}

/// `Hello` 阶段的全部校验（执行点见设计文档 8.5）
pub(super) async fn authorize(
    deps: AuthDeps<'_>,
    hello: &Hello,
    carrier: &str,
    secure: bool,
    peer_ip: IpAddr,
) -> Result<(ClientRow, ClientPolicy), Rejected> {
    proto_gate(hello)?;

    let loaded = deps.security.current();
    let grace_ms = loaded.settings.token_grace_hours as i64 * 3_600_000;

    let hash = frl_proto::invite::token_hash_hex(&hello.token);
    let client = deps
        .store
        .find_client_by_token_hash(&hash, grace_ms)
        .await
        .map_err(|err| reject(ErrorCode::Internal, None, &format!("查询客户端失败: {err}")))?
        .ok_or_else(|| reject_credential("token 无效"))?;

    if client.enabled == 0 {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::Disabled),
            "客户端已被停用",
        ));
    }

    let now = now_ms();
    // 首次接入截止只对「从未接入过」的客户端生效
    if client.enrolled_at.is_none()
        && let Some(deadline) = client.enroll_expires_at
        && now > deadline
    {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::EnrollExpired),
            "接入码已过首次接入截止时间，请重新签发",
        ));
    }
    if let Some(deadline) = client.token_expires_at
        && now > deadline
    {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::TokenExpired),
            "凭据已到期，请重新签发接入码",
        ));
    }

    // 策略非法时拒绝接入：回退到默认值等于静默放宽安全约束
    let policy = ClientPolicy::parse(&client.policy_json).map_err(|err| {
        tracing::warn!(client = %client.name, error = %err, "客户端策略 JSON 非法");
        reject(
            ErrorCode::PolicyDenied,
            None,
            "客户端策略配置非法，请联系服务端管理员",
        )
    })?;

    if !policy.carrier_allowed(carrier) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::CarrierDenied),
            &format!("承载 {carrier} 未被该客户端允许"),
        ));
    }
    // 预设层面：strict 只放行真正加密的通道（按握手事实，明文 httpupgrade 也不行）
    if !security::carrier_allowed_by_preset(loaded.preset, secure) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::CarrierDenied),
            &format!(
                "当前预设 {} 不允许明文承载 {carrier}",
                loaded.preset.as_str()
            ),
        ));
    }
    // IP 白名单：配了就强制执行；全局开启白名单时，没配的客户端拒绝接入
    if policy.ip_allowlist.is_empty() {
        if loaded.settings.ip_allowlist_enabled {
            return Err(reject(
                ErrorCode::Unauthorized,
                Some(Reason::IpDenied),
                "全局已启用 IP 白名单，但该客户端未配置 ip_allowlist",
            ));
        }
    } else {
        match frl_proto::rule::ip_allowed(&policy.ip_allowlist, peer_ip) {
            Ok(true) => {}
            Ok(false) => {
                return Err(reject(
                    ErrorCode::Unauthorized,
                    Some(Reason::IpDenied),
                    &format!("来源 IP {peer_ip} 不在白名单内"),
                ));
            }
            Err(err) => {
                tracing::warn!(client = %client.name, error = %err, "IP 白名单规则非法");
                return Err(reject(
                    ErrorCode::PolicyDenied,
                    None,
                    "客户端 IP 白名单配置非法，请检查规则格式",
                ));
            }
        }
    }
    if !secure && (!deps.allow_plaintext_token || loaded.preset.requires_secure_carrier()) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::PlaintextDenied),
            "明文承载不允许携带 token（需在 TOML 打开 allow_plaintext_token）",
        ));
    }

    Ok((client, policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{Preset, Security};
    use crate::store::Store;

    fn hello(ver: u16) -> Hello {
        Hello {
            proto_ver: ver,
            client_ver: "0.0.0-test".to_string(),
            carrier: "tls".to_string(),
            token: "token".to_string(),
            name: None,
            hostname: None,
            slot: 0,
            caps: Vec::new(),
        }
    }

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-auth-test-{}-{}-{}",
            std::process::id(),
            seq,
            nanos
        ));
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    fn security() -> Security {
        Security::new(
            Preset::Balanced,
            Preset::Balanced.baseline(),
            Default::default(),
            false,
            false,
        )
    }

    fn deps<'a>(store: &'a Store, security: &'a Security) -> AuthDeps<'a> {
        AuthDeps {
            store,
            security,
            allow_plaintext_token: false,
        }
    }

    fn peer(ip: &str) -> IpAddr {
        ip.parse().expect("测试地址")
    }

    #[test]
    fn accepts_the_current_version() {
        assert!(proto_gate(&hello(PROTO_VER)).is_ok());
    }

    /// 窗口下限必须放行：这正是「服务端先升、客户端后升」能用起来的前提
    #[test]
    fn accepts_the_window_floor() {
        assert!(
            proto_gate(&hello(PROTO_VER_MIN)).is_ok(),
            "兼容窗口下限 {PROTO_VER_MIN} 被拒绝，滚动升级会全量断连"
        );
    }

    /// 两侧越界都必须拒绝，且必须报 ProtocolMismatch（客户端据此走长退避）
    #[test]
    fn rejects_outside_the_window() {
        let newer = proto_gate(&hello(PROTO_VER + 1)).expect_err("高于服务端版本必须拒绝");
        assert_eq!(newer.code, ErrorCode::ProtocolMismatch);

        if PROTO_VER_MIN > 1 {
            let older = proto_gate(&hello(PROTO_VER_MIN - 1)).expect_err("低于窗口下限必须拒绝");
            assert_eq!(older.code, ErrorCode::ProtocolMismatch);
        }
    }

    /// 拒绝信息要把可接受区间写出来，否则排障只能靠猜
    #[test]
    fn rejection_message_states_the_window() {
        let rejected = proto_gate(&hello(PROTO_VER + 1)).expect_err("应当拒绝");
        assert!(rejected.message.contains(&PROTO_VER_MIN.to_string()));
        assert!(rejected.message.contains(&PROTO_VER.to_string()));
    }

    /// 回归：只有「凭据无效」计入 fail2ban。
    ///
    /// 早先所有鉴权拒绝都会累计封禁，凭据过期/停用/策略拒绝的合法客户端重连几次
    /// 就会连同 NAT 邻居一起被封在 accept 阶段，连 Error 帧都收不到。
    #[tokio::test]
    async fn invalid_token_is_the_only_failure_counted_by_fail2ban() {
        let (store, dir) = temp_store().await;
        let security = security();
        let mut h = hello(PROTO_VER);
        h.token = "not-a-real-token".to_string();

        let rejected = authorize(
            deps(&store, &security),
            &h,
            "tls",
            true,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("无效 token 必须拒绝");
        assert_eq!(rejected.code, ErrorCode::Unauthorized);
        assert!(rejected.count_failure, "无效 token 应计入 fail2ban");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn disabled_client_denial_is_not_counted() {
        let (store, dir) = temp_store().await;
        let security = security();
        let (id, token) = store
            .add_client("disabled-test", None, None, None)
            .await
            .expect("新增客户端");
        store
            .update_client(id, None, Some(false), None)
            .await
            .expect("停用客户端");

        let mut h = hello(PROTO_VER);
        h.token = token;
        let rejected = authorize(
            deps(&store, &security),
            &h,
            "tls",
            true,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("停用客户端必须拒绝");
        assert_eq!(rejected.reason, Some(Reason::Disabled));
        assert!(
            !rejected.count_failure,
            "停用属于策略拒绝，不得计入 fail2ban"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn expired_token_is_not_counted() {
        let (store, dir) = temp_store().await;
        let security = security();
        let (_, token) = store
            .add_client("expired-test", None, Some(now_ms() - 1_000), None)
            .await
            .expect("新增客户端");

        let mut h = hello(PROTO_VER);
        h.token = token;
        let rejected = authorize(
            deps(&store, &security),
            &h,
            "tls",
            true,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("过期凭据必须拒绝");
        assert_eq!(rejected.reason, Some(Reason::TokenExpired));
        assert!(!rejected.count_failure, "凭据过期不得计入 fail2ban");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ip_denial_is_not_counted() {
        let (store, dir) = temp_store().await;
        let security = security();
        let (id, token) = store
            .add_client("ip-test", None, None, None)
            .await
            .expect("新增客户端");
        store
            .update_client_policy(id, r#"{"ip_allowlist":["10.0.0.0/8"]}"#)
            .await
            .expect("写入策略");

        let mut h = hello(PROTO_VER);
        h.token = token;
        let rejected = authorize(
            deps(&store, &security),
            &h,
            "tls",
            true,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("来源不在白名单必须拒绝");
        assert_eq!(rejected.reason, Some(Reason::IpDenied));
        assert!(!rejected.count_failure, "来源策略拒绝不得计入 fail2ban");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 回归：明文 HTTP Upgrade 与加密 `httpupgrade` 同名。
    /// 鉴权看的是通道是否真的加密，不能按 `hello.carrier` 的名字放行。
    #[tokio::test]
    async fn plaintext_channel_cannot_borrow_an_encrypted_name() {
        let (store, dir) = temp_store().await;
        let security = security();
        let (_, token) = store
            .add_client("plaintext-httpupgrade", None, None, None)
            .await
            .expect("新增客户端");

        let mut h = hello(PROTO_VER);
        h.token = token;
        h.carrier = "httpupgrade".to_string();
        let rejected = authorize(
            deps(&store, &security),
            &h,
            "httpupgrade",
            false,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("明文通道即便叫 httpupgrade 也必须拒绝");
        assert_eq!(rejected.reason, Some(Reason::PlaintextDenied));
        assert!(!rejected.count_failure, "明文拒绝不得计入 fail2ban");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// strict 预设只认「通道实际加密」：明文 httpupgrade 不能靠方式名绕过
    #[tokio::test]
    async fn strict_rejects_plaintext_httpupgrade_by_handshake_fact() {
        let (store, dir) = temp_store().await;
        let security = Security::new(
            Preset::Strict,
            Preset::Strict.baseline(),
            Default::default(),
            false,
            false,
        );
        let (_, token) = store
            .add_client("strict-plaintext", None, None, None)
            .await
            .expect("新增客户端");

        let mut h = hello(PROTO_VER);
        h.token = token;
        h.carrier = "httpupgrade".to_string();
        let rejected = authorize(
            deps(&store, &security),
            &h,
            "httpupgrade",
            false,
            peer("203.0.113.9"),
        )
        .await
        .expect_err("strict 下明文通道必须拒绝");
        assert_eq!(rejected.reason, Some(Reason::CarrierDenied));
        assert!(!rejected.count_failure);
        let _ = std::fs::remove_dir_all(dir);
    }
}
