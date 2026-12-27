//! 数据流流头：`[tunnel_id: u32 BE][kind: u8][flags: u8]`，固定 6 字节。
//!
//! 服务端在每条公网连接对应的流上先写流头，再转发原始字节。
//!
//! `flags` 低 2 位是 PROXY protocol 模式（0 关闭 / 1 v1 / 2 v2），第 2、3 位分别
//! 标记源地址与目的地址是否为 IPv6。模式非 0 时，流头后面紧跟地址块
//! `[src addr][dst addr][src port: u16][dst port: u16]`，由客户端据此在连上内网
//! 目标后写入一段标准 PROXY 前缀，让目标拿到真实来源地址。

use std::net::{IpAddr, SocketAddr};

/// 流头固定部分长度（不含可选地址块）
pub const STREAM_HEAD_LEN: usize = 6;

/// 地址块最大长度：源与目的都是 IPv6 时 `16 + 16 + 2 + 2`
pub const STREAM_ADDR_MAX_LEN: usize = 36;

/// 流头编码缓冲的最大容量（固定部分 + 最大地址块）
pub const STREAM_HEAD_MAX_LEN: usize = STREAM_HEAD_LEN + STREAM_ADDR_MAX_LEN;

/// PROXY protocol 模式（**线格式**）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ProxyMode {
    /// 不注入（默认）：流上的首个字节就是业务字节
    #[default]
    None = 0,
    /// 文本格式 `PROXY TCP4/TCP6 …\r\n`
    V1 = 1,
    /// 二进制格式（12 字节签名 + 地址）
    V2 = 2,
}

impl ProxyMode {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::None,
            1 => Self::V1,
            2 => Self::V2,
            _ => return None,
        })
    }

    /// 与数据库 `tunnels.proxy_proto` 一致的字符串
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }

    /// 解析配置值；空串视为 `none`（旧数据与旧配置没有这一列）
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Self::None,
            "v1" => Self::V1,
            "v2" => Self::V2,
            _ => return None,
        })
    }
}

/// 一条流的源/目的地址（PROXY 头里的两个地址）
///
/// IPv4-mapped 的 IPv6（`::ffff:1.2.3.4`）会被归一化成 IPv4：否则 v1 只能写成
/// `TCP6`，而大量网关只接受 `TCP4`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamAddrs {
    pub src: SocketAddr,
    pub dst: SocketAddr,
}

impl StreamAddrs {
    pub fn new(src: SocketAddr, dst: SocketAddr) -> Self {
        Self {
            src: normalize(src),
            dst: normalize(dst),
        }
    }
}

fn normalize(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

/// 两端统一成 IPv6（v4 映射成 v4-mapped），用于 v2 的族字段只有一个的场合
fn promote(addr: SocketAddr) -> std::net::Ipv6Addr {
    match addr.ip() {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    }
}

/// 数据流类型（**线格式**，与 `tunnels.kind` 不是同一个集合）
///
/// `sni` 隧道在线上仍然是 `Tcp`：SNI 分流只发生在服务端的公网监听侧，隧道里
/// 跑的还是原始字节。健康状态不再占用流类型：客户端用真实数据连接被动判定，
/// 随 `StatsSync` 上报（见 `msg::TunnelStats::health`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    Tcp = 1,
    Udp = 2,
}

impl StreamKind {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Tcp,
            2 => Self::Udp,
            _ => return None,
        })
    }

    /// 与数据库 `tunnels.kind` 一致的字符串
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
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
    /// 用错会让管理与策略层拒绝合法的 `sni`。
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
    pub proxy: ProxyMode,
    /// `proxy != None` 时必须存在；`Udp` 流恒为 `None`
    pub addr: Option<StreamAddrs>,
}

impl StreamHead {
    pub fn new(tunnel_id: u32, kind: StreamKind) -> Self {
        Self {
            tunnel_id,
            kind,
            proxy: ProxyMode::None,
            addr: None,
        }
    }

    /// TCP 流：按隧道配置决定是否携带 PROXY 地址
    pub fn tcp(tunnel_id: u32, proxy: ProxyMode, src: SocketAddr, dst: SocketAddr) -> Self {
        Self {
            tunnel_id,
            kind: StreamKind::Tcp,
            proxy,
            addr: Some(StreamAddrs::new(src, dst)),
        }
    }

    /// 固定部分之后还需要读多少字节（客户端据此决定续读长度）
    pub fn extra_len(fixed: &[u8]) -> usize {
        if fixed.len() < STREAM_HEAD_LEN {
            return 0;
        }
        let flags = fixed[5];
        if flags & 0b11 == 0 {
            return 0;
        }
        let src = if flags & 0b100 != 0 { 16 } else { 4 };
        let dst = if flags & 0b1000 != 0 { 16 } else { 4 };
        src + dst + 4
    }

    /// 编码流头（含可选地址块）
    ///
    /// 模式非 0 却没有地址时退化为 `None`：宁可少注入一段头，也不能写出一段
    /// 声称有地址却没有内容的流头（对端会把它当成业务字节）。
    pub fn encode(self) -> Vec<u8> {
        let mut buf = [0u8; STREAM_HEAD_MAX_LEN];
        let len = self.encode_into(&mut buf);
        buf[..len].to_vec()
    }

    /// 编码到调用方提供的栈缓冲，返回有效长度（≤ [`STREAM_HEAD_MAX_LEN`]）
    ///
    /// 每条连接一次流头：走这里可省掉 [`encode`](Self::encode) 的整块堆分配。
    pub fn encode_into(self, out: &mut [u8; STREAM_HEAD_MAX_LEN]) -> usize {
        let with_addr = self.proxy != ProxyMode::None && self.addr.is_some();
        let mode = if with_addr {
            self.proxy
        } else {
            ProxyMode::None
        };
        let mut flags = mode.as_u8();
        if let Some(addrs) = self.addr.filter(|_| with_addr) {
            if addrs.src.is_ipv6() {
                flags |= 0b100;
            }
            if addrs.dst.is_ipv6() {
                flags |= 0b1000;
            }
        }
        out[..4].copy_from_slice(&self.tunnel_id.to_be_bytes());
        out[4] = self.kind.as_u8();
        out[5] = flags;
        let mut pos = STREAM_HEAD_LEN;
        if let Some(addrs) = self.addr.filter(|_| with_addr) {
            pos = write_addr(out, pos, addrs.src.ip());
            pos = write_addr(out, pos, addrs.dst.ip());
            out[pos..pos + 2].copy_from_slice(&addrs.src.port().to_be_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&addrs.dst.port().to_be_bytes());
            pos += 2;
        }
        pos
    }

    pub fn decode(buf: &[u8]) -> Result<Self, StreamHeadError> {
        if buf.len() < STREAM_HEAD_LEN {
            return Err(StreamHeadError::Short);
        }
        let kind = StreamKind::from_u8(buf[4]).ok_or(StreamHeadError::UnknownKind(buf[4]))?;
        let flags = buf[5];
        let proxy =
            ProxyMode::from_u8(flags & 0b11).ok_or(StreamHeadError::UnknownProxy(flags & 0b11))?;
        let mut head = Self {
            tunnel_id: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
            kind,
            proxy,
            addr: None,
        };
        if proxy == ProxyMode::None {
            return Ok(head);
        }
        let extra = Self::extra_len(buf);
        if buf.len() < STREAM_HEAD_LEN + extra {
            return Err(StreamHeadError::Short);
        }
        let mut pos = STREAM_HEAD_LEN;
        let src = read_addr(buf, &mut pos, flags & 0b100 != 0)?;
        let dst = read_addr(buf, &mut pos, flags & 0b1000 != 0)?;
        let sport = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let dport = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]);
        head.addr = Some(StreamAddrs {
            src: SocketAddr::new(src, sport),
            dst: SocketAddr::new(dst, dport),
        });
        Ok(head)
    }

    /// 渲染客户端要写给内网目标的 PROXY 前缀；`None` 模式返回 `None`
    pub fn proxy_prefix(&self) -> Option<Vec<u8>> {
        let addrs = self.addr?;
        match self.proxy {
            ProxyMode::None => None,
            ProxyMode::V1 => Some(render_v1(addrs)),
            ProxyMode::V2 => Some(render_v2(addrs)),
        }
    }
}

fn push_addr(out: &mut Vec<u8>, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => out.extend_from_slice(&v4.octets()),
        IpAddr::V6(v6) => out.extend_from_slice(&v6.octets()),
    }
}

fn write_addr(out: &mut [u8; STREAM_HEAD_MAX_LEN], pos: usize, ip: IpAddr) -> usize {
    match ip {
        IpAddr::V4(v4) => {
            let bytes = v4.octets();
            out[pos..pos + bytes.len()].copy_from_slice(&bytes);
            pos + bytes.len()
        }
        IpAddr::V6(v6) => {
            let bytes = v6.octets();
            out[pos..pos + bytes.len()].copy_from_slice(&bytes);
            pos + bytes.len()
        }
    }
}

fn read_addr(buf: &[u8], pos: &mut usize, v6: bool) -> Result<IpAddr, StreamHeadError> {
    let len = if v6 { 16 } else { 4 };
    let slice = buf.get(*pos..*pos + len).ok_or(StreamHeadError::Short)?;
    *pos += len;
    Ok(if v6 {
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(slice);
        IpAddr::V6(bytes.into())
    } else {
        IpAddr::V4([slice[0], slice[1], slice[2], slice[3]].into())
    })
}

/// v1：文本行 `PROXY TCP4 src dst sport dport\r\n`
fn render_v1(addrs: StreamAddrs) -> Vec<u8> {
    if addrs.src.is_ipv4() && addrs.dst.is_ipv4() {
        return format!(
            "PROXY TCP4 {} {} {} {}\r\n",
            addrs.src.ip(),
            addrs.dst.ip(),
            addrs.src.port(),
            addrs.dst.port()
        )
        .into_bytes();
    }
    // 混族时统一提升为 v6：v1 的协议字段只能二选一，写 TCP4 却塞 IPv6 是非法的
    format!(
        "PROXY TCP6 {} {} {} {}\r\n",
        promote(addrs.src),
        promote(addrs.dst),
        addrs.src.port(),
        addrs.dst.port()
    )
    .into_bytes()
}

/// v2：12 字节签名 + `[ver_cmd][fam][len: u16]` + 地址
fn render_v2(addrs: StreamAddrs) -> Vec<u8> {
    const SIG: [u8; 12] = [
        0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
    ];
    let v4 = addrs.src.is_ipv4() && addrs.dst.is_ipv4();
    let (fam, len) = if v4 { (0x11, 12u16) } else { (0x21, 36u16) };
    let mut out = Vec::with_capacity(16 + len as usize);
    out.extend_from_slice(&SIG);
    out.push(0x21); // version 2 + PROXY
    out.push(fam); // AF_INET/AF_INET6 + STREAM
    out.extend_from_slice(&len.to_be_bytes());
    if v4 {
        push_addr(&mut out, addrs.src.ip());
        push_addr(&mut out, addrs.dst.ip());
    } else {
        out.extend_from_slice(&promote(addrs.src).octets());
        out.extend_from_slice(&promote(addrs.dst).octets());
    }
    out.extend_from_slice(&addrs.src.port().to_be_bytes());
    out.extend_from_slice(&addrs.dst.port().to_be_bytes());
    out
}

/// 流头解析错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamHeadError {
    #[error("流头不足 {STREAM_HEAD_LEN} 字节")]
    Short,
    #[error("未知数据流类型 {0}")]
    UnknownKind(u8),
    #[error("未知 PROXY 模式 {0}")]
    UnknownProxy(u8),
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
    let mut out = Vec::with_capacity(UDP_FRAME_LEN + payload.len());
    encode_udp_frame_into(&mut out, payload)?;
    Ok(out)
}

/// 把 `[len u16 BE][payload]` 编码进可复用缓冲（先清空）
///
/// UDP 数据面每个包都要发一帧，逐包新建 `Vec` 等于给高 pps 场景平白加一次分配 +
/// 一次拷贝；调用方持有一个 scratch 反复用，只付拷贝这一次。
pub fn encode_udp_frame_into(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), UdpFrameError> {
    check_udp_payload(payload)?;
    out.clear();
    push_udp_frame(out, payload);
    Ok(())
}

/// 把 `[len u16 BE][payload]` 追加到缓冲末尾（不清空）
///
/// 供写合并使用：一帧一帧追加后一次写出，流上仍是连续排列的 `[len][payload]`，
/// 与逐包写完全兼容；校验口径与 [`encode_udp_frame_into`] 一致。
pub fn append_udp_frame(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), UdpFrameError> {
    check_udp_payload(payload)?;
    push_udp_frame(out, payload);
    Ok(())
}

fn check_udp_payload(payload: &[u8]) -> Result<(), UdpFrameError> {
    if payload.is_empty() {
        return Err(UdpFrameError::Empty);
    }
    if payload.len() > UDP_MAX_PAYLOAD {
        return Err(UdpFrameError::TooLarge);
    }
    Ok(())
}

fn push_udp_frame(out: &mut Vec<u8>, payload: &[u8]) {
    out.reserve(UDP_FRAME_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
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
    use crate::test_rng::SplitMix64;

    #[test]
    fn roundtrip() {
        for kind in [StreamKind::Tcp, StreamKind::Udp] {
            let head = StreamHead::new(7, kind);
            let bytes = head.encode();
            assert_eq!(bytes.len(), STREAM_HEAD_LEN);
            assert_eq!(StreamHead::decode(&bytes).unwrap(), head);
        }
    }

    /// 栈缓冲编码与堆分配版本逐字节一致（数据面每连接走 `encode_into`）
    #[test]
    fn encode_into_matches_encode() {
        let heads = [
            StreamHead::new(7, StreamKind::Udp),
            StreamHead::tcp(
                9,
                ProxyMode::None,
                "1.2.3.4:51234".parse().unwrap(),
                "5.6.7.8:443".parse().unwrap(),
            ),
            StreamHead::tcp(
                9,
                ProxyMode::V1,
                "1.2.3.4:51234".parse().unwrap(),
                "5.6.7.8:443".parse().unwrap(),
            ),
            StreamHead::tcp(
                9,
                ProxyMode::V2,
                "[2001:db8::1]:51234".parse().unwrap(),
                "[2001:db8::2]:443".parse().unwrap(),
            ),
            StreamHead::tcp(
                9,
                ProxyMode::V1,
                "[2001:db8::1]:51234".parse().unwrap(),
                "5.6.7.8:443".parse().unwrap(),
            ),
        ];
        for head in heads {
            let mut buf = [0u8; STREAM_HEAD_MAX_LEN];
            let len = head.encode_into(&mut buf);
            assert_eq!(&buf[..len], head.encode().as_slice());
            if head.proxy != ProxyMode::None {
                assert_eq!(StreamHead::decode(&buf[..len]).unwrap(), head);
            }
            assert_eq!(len, STREAM_HEAD_LEN + StreamHead::extra_len(&buf[..len]));
        }
    }

    /// 3 曾是健康探测流，已随「被动健康上报」删除：必须当成未知类型拒绝
    #[test]
    fn retired_probe_kind_is_rejected() {
        assert_eq!(StreamKind::from_u8(3), None);
        assert_eq!(
            StreamHead::decode(&[0, 0, 0, 1, 3, 0]),
            Err(StreamHeadError::UnknownKind(3))
        );
    }

    /// PROXY 地址块：v4 / v6 / 混族都要能原样往返，且长度可被 `extra_len` 预测
    #[test]
    fn proxy_head_roundtrip_covers_all_families() {
        let cases = [
            (
                "1.2.3.4:51234".parse().unwrap(),
                "5.6.7.8:443".parse().unwrap(),
            ),
            (
                "[2001:db8::1]:51234".parse().unwrap(),
                "[2001:db8::2]:443".parse().unwrap(),
            ),
            (
                "1.2.3.4:1".parse().unwrap(),
                "[2001:db8::2]:443".parse().unwrap(),
            ),
        ];
        for (src, dst) in cases {
            for mode in [ProxyMode::V1, ProxyMode::V2] {
                let head = StreamHead::tcp(9, mode, src, dst);
                let bytes = head.encode();
                assert_eq!(StreamHead::extra_len(&bytes), bytes.len() - STREAM_HEAD_LEN);
                assert_eq!(StreamHead::decode(&bytes).unwrap(), head);
            }
        }
    }

    /// IPv4-mapped 必须归一化成 v4，否则 v1 前缀只能写成 TCP6
    #[test]
    fn mapped_v4_is_normalized() {
        let head = StreamHead::tcp(
            1,
            ProxyMode::V1,
            "[::ffff:203.0.113.7]:51234".parse().unwrap(),
            "198.51.100.1:443".parse().unwrap(),
        );
        assert!(head.addr.unwrap().src.is_ipv4());
        assert_eq!(
            String::from_utf8(head.proxy_prefix().unwrap()).unwrap(),
            "PROXY TCP4 203.0.113.7 198.51.100.1 51234 443\r\n"
        );
    }

    /// v2 的签名字节与长度字段必须逐字节正确（对端按固定格式解析）
    #[test]
    fn proxy_v2_wire_format() {
        let head = StreamHead::tcp(
            1,
            ProxyMode::V2,
            "203.0.113.7:51234".parse().unwrap(),
            "198.51.100.1:443".parse().unwrap(),
        );
        let prefix = head.proxy_prefix().unwrap();
        assert_eq!(
            &prefix[..12],
            b"\r\n\r\n\x00\r\nQUIT\n",
            "v2 签名固定 12 字节"
        );
        assert_eq!(&prefix[12..16], &[0x21, 0x11, 0x00, 0x0C]);
        assert_eq!(&prefix[16..20], &[203, 0, 113, 7]);
        assert_eq!(&prefix[20..24], &[198, 51, 100, 1]);
        assert_eq!(&prefix[24..], &[0xC8, 0x22, 0x01, 0xBB]);
    }

    /// 关闭模式时绝不能产生前缀，否则会把 HTTP 请求行顶掉
    #[test]
    fn no_prefix_when_disabled() {
        let head = StreamHead::tcp(
            1,
            ProxyMode::None,
            "1.2.3.4:1".parse().unwrap(),
            "5.6.7.8:2".parse().unwrap(),
        );
        assert!(head.proxy_prefix().is_none());
        assert_eq!(head.encode().len(), STREAM_HEAD_LEN);
    }

    #[test]
    fn proxy_mode_parsing_matches_config_values() {
        assert_eq!(ProxyMode::parse(""), Some(ProxyMode::None));
        assert_eq!(ProxyMode::parse("none"), Some(ProxyMode::None));
        assert_eq!(ProxyMode::parse("V1"), Some(ProxyMode::V1));
        assert_eq!(ProxyMode::parse("v2"), Some(ProxyMode::V2));
        assert_eq!(ProxyMode::parse("v3"), None);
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
            StreamHead::decode(&[0, 0, 0, 1, 9, 0]),
            Err(StreamHeadError::UnknownKind(9))
        );
        assert_eq!(
            StreamHead::decode(&[0, 0, 0, 1, 1, 3]),
            Err(StreamHeadError::UnknownProxy(3))
        );
        // 声明了 PROXY 模式却缺少地址块：必须报 Short，不能把后续业务字节当地址
        assert_eq!(
            StreamHead::decode(&[0, 0, 0, 1, 1, 1, 4, 1, 2, 3]),
            Err(StreamHeadError::Short)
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
    fn udp_frame_into_reuses_buffer() {
        let mut scratch = Vec::with_capacity(64);
        encode_udp_frame_into(&mut scratch, b"hello").unwrap();
        assert_eq!(scratch, encode_udp_frame(b"hello").unwrap());
        // 复用同一个缓冲：上一包的字节必须被清掉，否则会把两个包粘在一起
        encode_udp_frame_into(&mut scratch, b"hi").unwrap();
        assert_eq!(scratch, encode_udp_frame(b"hi").unwrap());
        // 非法载荷要报错，且不能半截写入
        assert_eq!(
            encode_udp_frame_into(&mut scratch, &[]),
            Err(UdpFrameError::Empty)
        );
        assert_eq!(scratch, encode_udp_frame(b"hi").unwrap());
    }

    /// 写合并：多帧追加到同一缓冲后仍按顺序逐帧可解，非法载荷不污染已有缓冲
    #[test]
    fn append_udp_frame_keeps_order_and_rejects_bad_payload() {
        let mut scratch = Vec::new();
        append_udp_frame(&mut scratch, b"one").unwrap();
        append_udp_frame(&mut scratch, b"two!").unwrap();
        assert_eq!(
            scratch,
            [
                encode_udp_frame(b"one").unwrap(),
                encode_udp_frame(b"two!").unwrap()
            ]
            .concat()
        );
        assert_eq!(
            append_udp_frame(&mut scratch, &[]),
            Err(UdpFrameError::Empty)
        );
        assert_eq!(
            append_udp_frame(&mut scratch, &vec![0u8; UDP_MAX_PAYLOAD + 1]),
            Err(UdpFrameError::TooLarge)
        );
        // 非法追加失败后不得留下半截帧字节
        assert_eq!(
            scratch.len(),
            encode_udp_frame(b"one").unwrap().len() + encode_udp_frame(b"two!").unwrap().len()
        );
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

    /// 确定性伪随机覆盖 `StreamHead::decode`：任意输入不 panic，错误分类与 `Ok` 不变式精确成立
    ///
    /// 均匀随机字节命中合法 `kind` 仅 2/256，几乎进不了地址块解析；因此偶数轮把 `buf[4]`
    /// 锁定在 `{1,2}`、低 2 位（proxy 模式）取 0/1/2、bit2/3（地址族）自由组合，保证
    /// `Ok` 与地址块 `Short` 路径都被覆盖；奇数轮保持完全随机以覆盖未知 kind / proxy 分支。
    #[test]
    fn deterministic_random_stream_head_decode_follows_contract() {
        let mut rng = SplitMix64::new(0x4652_4C46_5354_5245); // "FRLFSTRE"
        for case in 0..4096usize {
            // 长度覆盖短头、6 + extra 各边界（12 / 24 / 36 字节地址块）与更长截断
            let len = match case % 8 {
                0 => rng.below(STREAM_HEAD_LEN),
                1 => STREAM_HEAD_LEN + rng.below(STREAM_ADDR_MAX_LEN),
                2 => STREAM_HEAD_LEN + 11,
                3 => STREAM_HEAD_LEN + 12,
                4 => STREAM_HEAD_MAX_LEN - 1,
                5 => STREAM_HEAD_MAX_LEN,
                6 => STREAM_HEAD_MAX_LEN + 1,
                _ => rng.below(STREAM_HEAD_MAX_LEN + 16),
            };
            let mut buf = vec![0u8; len];
            rng.fill_bytes(&mut buf);
            if case % 2 == 0 && len >= STREAM_HEAD_LEN {
                buf[4] = [1, 2][rng.below(2)];
                buf[5] = (buf[5] & 0b1111_1100) | (rng.below(3) as u8);
            }
            let ctx = format!("case={case} len={len} buf={buf:02x?}");
            let got = StreamHead::decode(&buf);
            if len < STREAM_HEAD_LEN {
                assert_eq!(got, Err(StreamHeadError::Short), "{ctx}");
                continue;
            }
            // 分支顺序与 decode 一致：kind 先于 proxy，再校验地址块长度
            if StreamKind::from_u8(buf[4]).is_none() {
                assert_eq!(got, Err(StreamHeadError::UnknownKind(buf[4])), "{ctx}");
                continue;
            }
            let mode = buf[5] & 0b11;
            if ProxyMode::from_u8(mode).is_none() {
                assert_eq!(got, Err(StreamHeadError::UnknownProxy(mode)), "{ctx}");
                continue;
            }
            let extra = StreamHead::extra_len(&buf);
            if len < STREAM_HEAD_LEN + extra {
                assert_eq!(got, Err(StreamHeadError::Short), "{ctx}");
                continue;
            }
            let head = got.unwrap_or_else(|e| panic!("{ctx}: 合法流头不应报错: {e}"));
            assert_eq!(
                head.tunnel_id,
                u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
                "{ctx}"
            );
            assert_eq!(head.kind, StreamKind::from_u8(buf[4]).unwrap(), "{ctx}");
            assert_eq!(head.proxy.as_u8(), mode, "{ctx}");
            assert_eq!(head.addr.is_some(), mode != 0, "{ctx}");
            if mode == 0 {
                // flags 高位（含 bit2/3）被忽略，不产生地址块
                assert_eq!(extra, 0, "{ctx}");
            } else {
                let addrs = head.addr.unwrap();
                assert_eq!(addrs.src.is_ipv6(), buf[5] & 0b100 != 0, "{ctx}");
                assert_eq!(addrs.dst.is_ipv6(), buf[5] & 0b1000 != 0, "{ctx}");
            }
            // 重新编码是规范化字节：长度符合 extra_len 预测，且再解稳定
            let encoded = head.encode();
            assert_eq!(encoded.len(), STREAM_HEAD_LEN + extra, "{ctx}");
            assert_eq!(StreamHead::decode(&encoded), Ok(head), "{ctx}");
            let mut canonical = buf[..STREAM_HEAD_LEN + extra].to_vec();
            // 高位保留位不落盘；proxy 为 None 时地址族位（bit2/3）同样清零
            canonical[5] = if mode == 0 { 0 } else { buf[5] & 0b1111 };
            assert_eq!(encoded, canonical, "{ctx}");
        }
    }

    /// `decode_udp_len` 输入只有 16 位：直接穷举 65536 个值，覆盖全部边界且强于随机采样
    #[test]
    fn decode_udp_len_matches_spec_for_every_u16() {
        for raw in 0u16..=u16::MAX {
            let got = decode_udp_len(raw.to_be_bytes());
            let expected = if raw == 0 {
                Err(UdpFrameError::Empty)
            } else if raw as usize > UDP_MAX_PAYLOAD {
                Err(UdpFrameError::TooLarge)
            } else {
                Ok(raw as usize)
            };
            assert_eq!(got, expected, "raw={raw}");
        }
    }
}
