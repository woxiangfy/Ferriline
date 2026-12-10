//! 接入码编解码。
//!
//! 形如 `frl1://<base64url(JSON)>`，内嵌 token、接入点列表、服务端证书 SPKI 指纹。
//! 有效期不进接入码：一律以服务端为准，避免客户端篡改或与服务端漂移。
//!
//! v2（ADR-014）起端点含义变了：v1 的 `c` 是「承载」（一个承载一个端口），v2 的 `x` 是
//! 「接入点的传输族」（`tcp` / `udp`），具体承载在该接入点内协商。解析保留 v1 双读。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 接入码 scheme
pub const SCHEME: &str = "frl1://";
/// 当前接入码版本（v2：接入点模型）
pub const INVITE_VERSION: u8 = 2;
/// 仍可解析的最低版本（v1 走旧的「按承载回退」语义）
pub const INVITE_VERSION_MIN: u8 = 1;

/// 单个端点 / 接入点
///
/// v1：`{"c":"tls","a":"host:8024"}`；v2：`{"x":"tcp","a":"host:8024"}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteEndpoint {
    /// v1：承载名（`tls` / `wss` / `httpupgrade` / `quic` / `ws` / `tcp`）
    #[serde(rename = "c", default, skip_serializing_if = "Option::is_none")]
    pub carrier: Option<String>,
    /// v2：传输族（`tcp` / `udp`）
    #[serde(rename = "x", default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// `host:port`
    #[serde(rename = "a")]
    pub addr: String,
    /// 握手路径（ADR-015 起由服务端按接入点自动生成，客户端照用即可）
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// v2 补充：该接入点允许的接入方式
    ///
    /// 缺省时客户端按族内全部已实现方式依次试（旧接入码行为）。带上它之后客户端不再
    /// 白试这个端口并不支持的方式——「这个端口只开 WSS」才有意义。
    /// 老客户端不认识这个键，serde 默认忽略未知字段，故属向后兼容的增量。
    #[serde(rename = "m", default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<String>>,
}

impl InviteEndpoint {
    /// v1 形态：指定承载
    pub fn new(carrier: impl Into<String>, addr: impl Into<String>) -> Self {
        Self {
            carrier: Some(carrier.into()),
            transport: None,
            addr: addr.into(),
            path: None,
            methods: None,
        }
    }

    /// v2 形态：指定接入点的传输族
    pub fn point(transport: impl Into<String>, addr: impl Into<String>) -> Self {
        Self {
            carrier: None,
            transport: Some(transport.into()),
            addr: addr.into(),
            path: None,
            methods: None,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.methods = Some(methods.into_iter().map(Into::into).collect());
        self
    }

    /// 该端点是否靠承载指定（v1 语义）
    pub fn is_carrier(&self) -> bool {
        self.carrier.is_some()
    }
}

/// 接入码载荷
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    /// 版本
    #[serde(rename = "v")]
    pub version: u8,
    /// 客户端 token
    #[serde(rename = "t")]
    pub token: String,
    /// 有序端点列表（按序尝试）
    #[serde(rename = "e")]
    pub endpoints: Vec<InviteEndpoint>,
    /// 服务端证书 SPKI SHA-256，格式 `sha256:<hex>`（V1 必填，服务端总是下发）
    #[serde(rename = "pin")]
    pub pin: String,
    /// 客户端显示名（可选）
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Invite {
    pub fn new(
        token: impl Into<String>,
        endpoints: Vec<InviteEndpoint>,
        pin: impl Into<String>,
    ) -> Self {
        Self {
            version: INVITE_VERSION,
            token: token.into(),
            endpoints,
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
    pub fn parse(text: &str) -> Result<Self, InviteError> {
        let text = text.trim();
        let body = text
            .strip_prefix(SCHEME)
            .ok_or(InviteError::InvalidScheme)?;
        let raw = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| InviteError::InvalidBase64)?;
        let invite: Self = serde_json::from_slice(&raw).map_err(|_| InviteError::InvalidJson)?;
        if invite.version < INVITE_VERSION_MIN || invite.version > INVITE_VERSION {
            return Err(InviteError::UnsupportedVersion(invite.version));
        }
        if invite.token.is_empty() {
            return Err(InviteError::MissingToken);
        }
        if invite.endpoints.is_empty() {
            return Err(InviteError::MissingEndpoints);
        }
        // 每个端点必须能判定「怎么连」：v1 靠承载，v2 靠传输族
        for endpoint in &invite.endpoints {
            let carrier_ok = endpoint
                .carrier
                .as_deref()
                .is_some_and(|name| !name.is_empty());
            let transport_ok = matches!(endpoint.transport.as_deref(), Some("tcp") | Some("udp"));
            if !carrier_ok && !transport_ok {
                return Err(InviteError::InvalidEndpoint(endpoint.addr.clone()));
            }
        }
        // 指纹必须合法：否则 客户端到建连阶段才失败，报错点离原因太远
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
    #[error("接入码版本 {0} 不受支持")]
    UnsupportedVersion(u8),
    #[error("接入码缺少 token")]
    MissingToken,
    #[error("接入码缺少端点")]
    MissingEndpoints,
    #[error("接入码端点 {0} 无法判定连接方式（v1 需要 c，v2 需要 x=tcp|udp）")]
    InvalidEndpoint(String),
    #[error("证书指纹格式非法（应为 sha256:<64 位 hex>）")]
    InvalidPin,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Invite {
        let mut invite = Invite::new(
            "test-token",
            vec![
                InviteEndpoint::new("tls", "127.0.0.1:8024"),
                InviteEndpoint::new("wss", "example.com:443").with_path("/__frl/bridge"),
            ],
            format_pin(&[7u8; 32]),
        );
        invite.name = Some("local".into());
        invite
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
        invite.endpoints.clear();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::MissingEndpoints)
        );

        let mut invite = sample();
        invite.pin = "md5:00".into();
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::InvalidPin)
        );
    }

    #[test]
    fn parse_v1_invite_still_works() {
        // v1 存量接入码必须继续可解析：承载写在 c 里，没有 x
        let v1 = r#"{"v":1,"t":"token","e":[{"c":"tls","a":"example.com:8024"}],"pin":"sha256:0707070707070707070707070707070707070707070707070707070707070707"}"#;
        let text = format!("{SCHEME}{}", URL_SAFE_NO_PAD.encode(v1.as_bytes()));
        let invite = Invite::parse(&text).unwrap();
        assert_eq!(invite.version, 1);
        assert_eq!(invite.endpoints[0].carrier.as_deref(), Some("tls"));
        assert!(invite.endpoints[0].transport.is_none());
    }

    #[test]
    fn v2_point_carries_transport_not_carrier() {
        let invite = Invite::new(
            "test-token",
            vec![
                InviteEndpoint::point("tcp", "example.com:8024"),
                InviteEndpoint::point("udp", "example.com:8027"),
            ],
            format_pin(&[7u8; 32]),
        );
        assert_eq!(invite.version, INVITE_VERSION);
        let parsed = Invite::parse(&invite.encode()).unwrap();
        assert_eq!(parsed.endpoints[0].transport.as_deref(), Some("tcp"));
        assert!(parsed.endpoints[1].carrier.is_none());
        // 序列化里不应出现空 c 字段（v2 不带承载）
        let body = invite.encode().strip_prefix(SCHEME).unwrap().to_string();
        let json = String::from_utf8(URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
        assert!(!json.contains("\"c\""), "v2 接入点不应序列化承载: {json}");
    }

    #[test]
    fn endpoint_without_carrier_or_transport_is_rejected() {
        let invite = Invite::new(
            "test-token",
            vec![InviteEndpoint {
                carrier: None,
                transport: Some("sctp".into()),
                addr: "example.com:1".into(),
                path: None,
                methods: None,
            }],
            format_pin(&[7u8; 32]),
        );
        assert_eq!(
            Invite::parse(&invite.encode()),
            Err(InviteError::InvalidEndpoint("example.com:1".into()))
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
