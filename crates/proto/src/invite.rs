//! 接入码编解码。
//!
//! 形如 `frl1://<base64url(JSON)>`，内嵌 token、服务器级握手路径、允许的接入方式、
//! 服务端证书 SPKI 指纹。**地址不进接入码**：服务端的公网 IP / 端口映射由客户端在连接时
//! 用 `--server` 显式提供，避免把 NAT 后的错误地址固化进凭据。有效期也不进接入码：
//! 一律以服务端为准。
//!
//! v3 起载荷是扁平的：`{"v":3,"t":"...","p":"/ws/<hex>","m":["wss","quic"],"pin":"sha256:..."}`。
//! `p` 是**服务器级**握手路径（所有接入点共用）；`m` 是所有启用接入点方式的并集，只作为
//! 「这台服务器支持哪些接入方式」的提示。客户端用 `--server host:port[,port]` 给出有序地址，
//! 同一时刻只用一个地址，故障时才切下一个。v1 / v2 已明确不支持（项目未发布，无存量码）。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 接入码 scheme
pub const SCHEME: &str = "frl1://";
/// 当前接入码版本（v3：扁平，去地址与端点数组）
pub const INVITE_VERSION: u8 = 3;

/// 接入码载荷
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    /// 版本
    #[serde(rename = "v")]
    pub version: u8,
    /// 客户端 token
    #[serde(rename = "t")]
    pub token: String,
    /// 服务器级握手路径（`/ws/<hex>`，所有接入点共用）
    #[serde(rename = "p")]
    pub path: String,
    /// 允许的接入方式（所有启用接入点方式的并集，按规范化顺序）
    #[serde(rename = "m")]
    pub methods: Vec<String>,
    /// 服务端证书 SPKI SHA-256，格式 `sha256:<hex>`（必填，服务端总是下发）
    #[serde(rename = "pin")]
    pub pin: String,
    /// 客户端显示名（可选）
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Invite {
    pub fn new(
        token: impl Into<String>,
        path: impl Into<String>,
        methods: Vec<String>,
        pin: impl Into<String>,
    ) -> Self {
        Self {
            version: INVITE_VERSION,
            token: token.into(),
            path: path.into(),
            methods,
            pin: pin.into(),
            name: None,
        }
    }

    /// 编码为 `frl1://...`
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("接入码序列化不会失败");
        format!("{SCHEME}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// 解析接入码，兼容首尾空白
    ///
    /// 只接受 v3：v1 / v2 是「端点数组 + 地址」的旧形态，与当前「地址外置、路径全局」的
    /// 连接模型不兼容。项目尚未发布，旧码直接拒绝并提示重新索取，比兼容两套模型更安全。
    pub fn parse(text: &str) -> Result<Self, InviteError> {
        let text = text.trim();
        let body = text
            .strip_prefix(SCHEME)
            .ok_or(InviteError::InvalidScheme)?;
        let raw = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| InviteError::InvalidBase64)?;
        let invite: Self = serde_json::from_slice(&raw).map_err(|_| InviteError::InvalidJson)?;
        if invite.version != INVITE_VERSION {
            return Err(InviteError::UnsupportedVersion(invite.version));
        }
        if invite.token.is_empty() {
            return Err(InviteError::MissingToken);
        }
        if invite.path.trim().is_empty() {
            return Err(InviteError::MissingPath);
        }
        if invite.methods.is_empty() {
            return Err(InviteError::MissingMethods);
        }
        // 指纹必须合法：否则客户端到建连阶段才失败，报错点离原因太远
        parse_pin(&invite.pin)?;
        Ok(invite)
    }

    /// 解析 SPKI pin
    pub fn pin_bytes(&self) -> Result<[u8; 32], InviteError> {
        parse_pin(&self.pin)
    }
}

/// 解析 `sha256:<64 位 hex>` 形式的 SPKI 指纹
pub fn parse_pin(pin: &str) -> Result<[u8; 32], InviteError> {
    let hex = pin.strip_prefix("sha256:").ok_or(InviteError::InvalidPin)?;
    if hex.len() != 64 {
        return Err(InviteError::InvalidPin);
    }
    let mut out = [0u8; 32];
    for (index, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let text = std::str::from_utf8(chunk).map_err(|_| InviteError::InvalidPin)?;
        out[index] = u8::from_str_radix(text, 16).map_err(|_| InviteError::InvalidPin)?;
    }
    Ok(out)
}

/// 生成 `sha256:<hex>` 形式的 SPKI 指纹
pub fn format_pin(digest: &[u8; 32]) -> String {
    let mut text = String::with_capacity(7 + 64);
    text.push_str("sha256:");
    for byte in digest {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// token 的十六进制 SHA-256（数据库只存该值）
pub fn token_hash_hex(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// 接入码错误
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InviteError {
    #[error("接入码必须以 {SCHEME} 开头")]
    InvalidScheme,
    #[error("接入码 base64 解码失败")]
    InvalidBase64,
    #[error("接入码 JSON 解析失败")]
    InvalidJson,
    #[error("接入码版本 {0} 不受支持（当前为 v3，请向服务端重新索取）")]
    UnsupportedVersion(u8),
    #[error("接入码缺少 token")]
    MissingToken,
    #[error("接入码缺少握手路径")]
    MissingPath,
    #[error("接入码缺少接入方式")]
    MissingMethods,
    #[error("证书指纹格式非法（应为 sha256:<64 位 hex>）")]
    InvalidPin,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Invite {
        let mut invite = Invite::new(
            "test-token",
            "/ws/abc123",
            vec!["wss".into(), "quic".into()],
            format_pin(&[7u8; 32]),
        );
        invite.name = Some("local".into());
        invite
    }

    fn decode_json(invite: &Invite) -> String {
        let body = invite.encode().strip_prefix(SCHEME).unwrap().to_string();
        String::from_utf8(URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
    }

    #[test]
    fn roundtrip() {
        let invite = sample();
        let text = invite.encode();
        assert!(text.starts_with(SCHEME));
        assert_eq!(Invite::parse(&text).unwrap(), invite);
        assert_eq!(invite.pin_bytes().unwrap(), [7u8; 32]);
    }

    #[test]
    fn v3_is_flat_without_addresses_or_endpoint_array() {
        let json = decode_json(&sample());
        assert!(json.contains("\"p\":\"/ws/abc123\""), "{json}");
        assert!(json.contains("\"m\":[\"wss\",\"quic\"]"), "{json}");
        assert!(!json.contains("\"e\""), "v3 不应再有端点数组: {json}");
        assert!(!json.contains("\"a\""), "v3 不应再带地址: {json}");
        assert!(!json.contains("\"x\""), "v3 不应再带传输族: {json}");
    }

    #[test]
    fn tolerate_surrounding_whitespace() {
        let text = format!("  {}\n", sample().encode());
        assert!(Invite::parse(&text).is_ok());
    }

    #[test]
    fn reject_bad_input() {
        assert_eq!(Invite::parse("http://x"), Err(InviteError::InvalidScheme));
        assert_eq!(Invite::parse("frl1://###"), Err(InviteError::InvalidBase64));

        let mut invite = sample();
        invite.version = 9;
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::UnsupportedVersion(9))
        );

        let mut invite = sample();
        invite.version = 2;
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::UnsupportedVersion(2)),
            "v2 旧形态应明确拒绝"
        );

        let mut invite = sample();
        invite.version = 1;
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::UnsupportedVersion(1)),
            "v1 旧形态应明确拒绝"
        );

        let mut invite = sample();
        invite.token.clear();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::MissingToken)
        );

        let mut invite = sample();
        invite.path.clear();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::MissingPath)
        );

        let mut invite = sample();
        invite.path = "   ".into();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::MissingPath),
            "纯空白路径等同于缺失"
        );

        let mut invite = sample();
        invite.methods.clear();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::MissingMethods)
        );

        let mut invite = sample();
        invite.pin = "md5:00".into();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::InvalidPin)
        );
    }

    #[test]
    fn pin_parsing() {
        assert_eq!(parse_pin("sha256:zz"), Err(InviteError::InvalidPin));
        assert_eq!(parse_pin("md5:00"), Err(InviteError::InvalidPin));
        assert_eq!(parse_pin(&format_pin(&[0u8; 32])).unwrap(), [0u8; 32]);
    }

    #[test]
    fn token_hash_is_stable() {
        // 与 `printf %s | sha256sum` 一致
        assert_eq!(
            token_hash_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
