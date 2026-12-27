//! 控制帧编解码。
//!
//! 帧格式：`[type: u8][flags: u8][payload_len: u32 BE][payload]`，
//! 数据流不使用该格式（数据流只用 5 字节流头 + 原始字节）。

use crate::msg::MsgType;

/// 帧头长度
pub const HEADER_LEN: usize = 6;
/// 普通控制帧载荷上限（1 MiB）
pub const MAX_PAYLOAD: usize = 1024 * 1024;
/// `ConfigSync` 载荷上限（4 MiB）
pub const MAX_CONFIG_PAYLOAD: usize = 4 * 1024 * 1024;

/// 帧头
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub msg_type: u8,
    /// 保留位：当前恒为 0，留给后续协商（如压缩/优先级），读侧忽略
    pub flags: u8,
    pub payload_len: u32,
}

impl FrameHeader {
    /// 用已知消息类型构造帧头
    pub fn new(msg_type: MsgType, flags: u8, payload_len: usize) -> Self {
        Self {
            msg_type: msg_type.as_u8(),
            flags,
            payload_len: payload_len as u32,
        }
    }

    /// 编码为 6 字节
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = self.msg_type;
        out[1] = self.flags;
        out[2..].copy_from_slice(&self.payload_len.to_be_bytes());
        out
    }

    /// 解码帧头，`buf` 至少 6 字节
    pub fn decode(buf: &[u8]) -> Result<Self, FrameError> {
        if buf.len() < HEADER_LEN {
            return Err(FrameError::ShortHeader);
        }
        Ok(Self {
            msg_type: buf[0],
            flags: buf[1],
            payload_len: u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]),
        })
    }

    /// 已知消息类型；未知类型返回 `None`，上层按 ADR-008 忽略该帧
    pub fn message_type(&self) -> Option<MsgType> {
        MsgType::from_u8(self.msg_type)
    }

    /// 校验载荷长度是否在上限内，返回 `usize`
    pub fn checked_len(&self, max: usize) -> Result<usize, FrameError> {
        let len = self.payload_len as usize;
        if len > max {
            return Err(FrameError::PayloadTooLarge(self.payload_len));
        }
        Ok(len)
    }
}

/// 帧编解码错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("帧头不足 {HEADER_LEN} 字节")]
    ShortHeader,
    #[error("帧载荷长度 {0} 超过上限")]
    PayloadTooLarge(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let header = FrameHeader::new(MsgType::Hello, 1, 42);
        let bytes = header.encode();
        assert_eq!(FrameHeader::decode(&bytes).unwrap(), header);
    }

    #[test]
    fn decode_short_header() {
        assert_eq!(
            FrameHeader::decode(&[1, 2, 3]),
            Err(FrameError::ShortHeader)
        );
    }

    #[test]
    fn reject_oversize_payload() {
        let header = FrameHeader::decode(&[1, 0, 0, 0x10, 0x00, 0x01]).unwrap();
        assert_eq!(
            header.checked_len(MAX_PAYLOAD),
            Err(FrameError::PayloadTooLarge(0x0010_0001))
        );
    }

    #[test]
    fn header_from_sticky_stream() {
        // 连续两帧紧邻：第一个头必须能从流前缀直接解出（粘包场景的基本假设）
        let mut stream = Vec::new();
        for payload in [b"a".as_slice(), b"bb".as_slice()] {
            let header = FrameHeader::new(MsgType::Ping, 0, payload.len());
            stream.extend_from_slice(&header.encode());
            stream.extend_from_slice(payload);
        }
        let header = FrameHeader::decode(&stream).unwrap();
        assert_eq!(header.msg_type, MsgType::Ping.as_u8());
        assert_eq!(header.checked_len(MAX_PAYLOAD).unwrap(), 1);
        // 第一帧总长 = 头 + 载荷
        let second = FrameHeader::decode(&stream[HEADER_LEN + 1..]).unwrap();
        assert_eq!(second.checked_len(MAX_PAYLOAD).unwrap(), 2);
    }

    /// 确定性伪随机覆盖：任意字节只允许 `ShortHeader` 或 `Ok`，且字段与线格式逐位一致
    ///
    /// `FrameHeader::decode` 只校验长度（未知 `msg_type` / `flags` 留给上层忽略），
    /// 所以 `len >= 6` 时对任何字节都必须 `Ok`；长度覆盖短头 0..=6 与更长的随机头。
    #[test]
    fn deterministic_random_bytes_follow_decode_contract() {
        let mut rng = crate::test_rng::SplitMix64::new(0x4652_4C46_5241_4D45); // "FRLFRAME"
        for case in 0..4096usize {
            let len = match case % 12 {
                n @ 0..=6 => n,
                n @ 7..=10 => 6 + (n - 7),
                _ => 6 + rng.below(8),
            };
            let mut buf = vec![0u8; len];
            rng.fill_bytes(&mut buf);
            let got = FrameHeader::decode(&buf);
            if len < HEADER_LEN {
                assert_eq!(
                    got,
                    Err(FrameError::ShortHeader),
                    "case={case} buf={buf:02x?}"
                );
                continue;
            }
            let head = got.unwrap_or_else(|e| {
                panic!("case={case} len={len} buf={buf:02x?}: 合法长度不应报错: {e}")
            });
            assert_eq!(head.msg_type, buf[0], "case={case}");
            assert_eq!(head.flags, buf[1], "case={case}");
            assert_eq!(
                head.payload_len,
                u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]),
                "case={case} buf={buf:02x?}"
            );
            assert_eq!(head.encode().as_slice(), &buf[..HEADER_LEN], "case={case}");
            let expected_len = if head.payload_len as usize > MAX_PAYLOAD {
                Err(FrameError::PayloadTooLarge(head.payload_len))
            } else {
                Ok(head.payload_len as usize)
            };
            assert_eq!(head.checked_len(MAX_PAYLOAD), expected_len, "case={case}");
        }
    }
}
