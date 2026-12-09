//! 数据流流头：`[tunnel_id: u32 BE][kind: u8]`，固定 5 字节。
//!
//! 服务端在每条公网连接对应的流上先写流头，再转发原始字节。

/// 流头长度
pub const STREAM_HEAD_LEN: usize = 5;

/// 数据流类型（**线格式**，与 `tunnels.kind` 不是同一个集合）
///
/// `sni` 隧道在线上仍然是 `Tcp`：SNI 分流只发生在服务端的公网监听侧，隧道里
/// 跑的还是原始字节。`Probe` 是服务端发起的健康探测流，不承载用户数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    Tcp = 1,
    Udp = 2,
    /// 健康检查：客户端连一下目标，成功写 1 字节即可
    Probe = 3,
}

impl StreamKind {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Tcp,
            2 => Self::Udp,
            3 => Self::Probe,
            _ => return None,
        })
    }

    /// 与数据库 `tunnels.kind` 一致的字符串
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Probe => "probe",
        }
    }

    /// 解析 `tunnels.kind` / 请求参数里的类型字符串
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "tcp" => Self::Tcp,
            "udp" => Self::Udp,
            _ => return None,
        })
    }

    /// 是否为受支持的**线格式**类型字符串（不含 `sni`，它属于隧道类型）
    ///
    /// 判断「建隧道参数是否合法」请用 [`is_tunnel_kind`]：两者不是同一个集合，
    /// 用错会让管理与策略层拒绝合法的 `sni`（见 `docs/full-review.md` §11 R10）。
    pub fn is_known(value: &str) -> bool {
        Self::parse(value).is_some()
    }
}

/// 隧道类型（数据库 `tunnels.kind`）：比线格式多一个 `sni`
pub const TUNNEL_KINDS: [&str; 3] = ["tcp", "udp", "sni"];

/// 是否为合法的隧道类型字符串
pub fn is_tunnel_kind(value: &str) -> bool {
    TUNNEL_KINDS.contains(&value)
}

/// 隧道类型对应的线格式流类型
///
/// `sni` 与 `tcp` 相同：分流在服务端监听侧完成，隧道里传原始字节。
pub fn stream_kind_of(tunnel_kind: &str) -> Option<StreamKind> {
    Some(match tunnel_kind {
        "tcp" | "sni" => StreamKind::Tcp,
        "udp" => StreamKind::Udp,
        _ => return None,
    })
}

/// 数据流流头
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHead {
    pub tunnel_id: u32,
    pub kind: StreamKind,
}

impl StreamHead {
    pub fn new(tunnel_id: u32, kind: StreamKind) -> Self {
        Self { tunnel_id, kind }
    }

    pub fn encode(self) -> [u8; STREAM_HEAD_LEN] {
        let mut out = [0u8; STREAM_HEAD_LEN];
        out[..4].copy_from_slice(&self.tunnel_id.to_be_bytes());
        out[4] = self.kind.as_u8();
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, StreamHeadError> {
        if buf.len() < STREAM_HEAD_LEN {
            return Err(StreamHeadError::Short);
        }
        let kind = StreamKind::from_u8(buf[4]).ok_or(StreamHeadError::UnknownKind(buf[4]))?;
        Ok(Self {
            tunnel_id: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
            kind,
        })
    }
}

/// 流头解析错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamHeadError {
    #[error("流头不足 {STREAM_HEAD_LEN} 字节")]
    Short,
    #[error("未知数据流类型 {0}")]
    UnknownKind(u8),
}

/// UDP 单包上限（IPv4 数据报最大载荷）
pub const UDP_MAX_PAYLOAD: usize = 65_507;

/// UDP 分帧头长度：`[len: u16 BE]`
pub const UDP_FRAME_LEN: usize = 2;

/// UDP 分帧错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UdpFrameError {
    #[error("UDP 包长度为 0")]
    Empty,
    #[error("UDP 包超出上限 {UDP_MAX_PAYLOAD} 字节")]
    TooLarge,
}

/// 编码一个 UDP 包：`[len u16 BE][payload]`
///
/// 载荷长度必须落在 1..=UDP_MAX_PAYLOAD，空包没有语义所以直接拒绝。
pub fn encode_udp_frame(payload: &[u8]) -> Result<Vec<u8>, UdpFrameError> {
    if payload.is_empty() {
        return Err(UdpFrameError::Empty);
    }
    if payload.len() > UDP_MAX_PAYLOAD {
        return Err(UdpFrameError::TooLarge);
    }
    let mut out = Vec::with_capacity(UDP_FRAME_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// 解析 UDP 分帧头，返回载荷长度
///
/// 编码侧限 1..=UDP_MAX_PAYLOAD，解码侧必须用同一口径：
/// 否则 65508..=65535 的声明长度能通过解码、却永远编码不出来。
pub fn decode_udp_len(bytes: [u8; UDP_FRAME_LEN]) -> Result<usize, UdpFrameError> {
    let len = u16::from_be_bytes(bytes) as usize;
    if len == 0 {
        return Err(UdpFrameError::Empty);
    }
    if len > UDP_MAX_PAYLOAD {
        return Err(UdpFrameError::TooLarge);
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for kind in [StreamKind::Tcp, StreamKind::Udp, StreamKind::Probe] {
            let head = StreamHead::new(7, kind);
            let bytes = head.encode();
            assert_eq!(bytes.len(), STREAM_HEAD_LEN);
            assert_eq!(StreamHead::decode(&bytes).unwrap(), head);
        }
    }

    /// `sni` 是隧道类型，不能当成线格式类型被接受
    #[test]
    fn sni_is_a_tunnel_kind_not_a_stream_kind() {
        assert!(is_tunnel_kind("sni"));
        assert!(!is_tunnel_kind("probe"));
        assert_eq!(stream_kind_of("sni"), Some(StreamKind::Tcp));
        assert_eq!(StreamKind::parse("sni"), None);
    }

    #[test]
    fn rejects_short_and_unknown() {
        assert_eq!(
            StreamHead::decode(&[0, 0, 0, 1]),
            Err(StreamHeadError::Short)
        );
        assert_eq!(
            StreamHead::decode(&[0, 0, 0, 1, 9]),
            Err(StreamHeadError::UnknownKind(9))
        );
    }

    #[test]
    fn udp_frame_roundtrip() {
        let frame = encode_udp_frame(b"hello").unwrap();
        assert_eq!(&frame[..2], &[0, 5]);
        assert_eq!(&frame[2..], b"hello");
        assert_eq!(decode_udp_len([frame[0], frame[1]]).unwrap(), 5);
    }

    #[test]
    fn udp_frame_rejects_invalid() {
        assert_eq!(encode_udp_frame(&[]), Err(UdpFrameError::Empty));
        assert_eq!(
            encode_udp_frame(&vec![0u8; UDP_MAX_PAYLOAD + 1]),
            Err(UdpFrameError::TooLarge)
        );
        assert_eq!(decode_udp_len([0, 0]), Err(UdpFrameError::Empty));
        // 最大合法长度必须被接受
        assert!(encode_udp_frame(&vec![0u8; UDP_MAX_PAYLOAD]).is_ok());
        // F8：解码与编码口径一致，超出上限的声明长度必须被拒（过去只查 0）
        let too_large = (UDP_MAX_PAYLOAD as u16 + 1).to_be_bytes();
        assert_eq!(decode_udp_len(too_large), Err(UdpFrameError::TooLarge));
        assert_eq!(decode_udp_len([0xff, 0xff]), Err(UdpFrameError::TooLarge));
        let max = (UDP_MAX_PAYLOAD as u16).to_be_bytes();
        assert_eq!(decode_udp_len(max).unwrap(), UDP_MAX_PAYLOAD);
    }
}
