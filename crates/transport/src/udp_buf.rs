//! UDP 回包接收缓冲：按需增长，避免每会话预置 65 KiB
//!
//! `UdpSocket::recv` / `try_recv` 在缓冲不足时会静默截断数据报，调用方拿不到
//! 「是否截断」的标记；直接按小缓冲收会悄悄转发出残缺载荷。这里用多留 1 字节的
//! 办法识别边界：当前上限为 `cap` 时缓冲长度为 `cap + 1`，
//! - 返回 `len <= cap`：数据报完整；
//! - 返回 `len == cap + 1`：数据报至少 `cap + 1` 字节（被截断或恰好 `cap + 1`），
//!   由调用方丢弃该包并扩容，下一包起按新容量接收；上限涨到 [`UDP_MAX_PAYLOAD`]
//!   后缓冲长度为 `UDP_MAX_PAYLOAD + 1`，大于任何合法 UDP 载荷，永远不会再截断。
//!
//! 常见小包会话只占约 2 KiB，只有真正收到大包才会增长到 65 KiB；每个会话最多
//! 增长数次，代价是每次增长丢一个触发扩容的边界包（UDP 本身允许丢包）。

use frl_proto::stream::UDP_MAX_PAYLOAD;

/// 初始接收上限：覆盖常见 MTU 内的数据报（回显、DNS、QUIC、WireGuard 等）
pub const INITIAL_DATAGRAM_CAPACITY: usize = 2 * 1024;

/// 接收缓冲（容量按需增长）
#[derive(Debug)]
pub struct DatagramRecvBuf {
    buf: Vec<u8>,
    /// 当前承诺能完整接收的最大数据报长度；实际缓冲长度恒为 `cap + 1`
    cap: usize,
}

impl Default for DatagramRecvBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl DatagramRecvBuf {
    /// 使用默认初始上限创建
    pub fn new() -> Self {
        Self::with_capacity(INITIAL_DATAGRAM_CAPACITY)
    }

    /// 指定初始上限（夹到 `1..=UDP_MAX_PAYLOAD`）
    pub fn with_capacity(cap: usize) -> Self {
        let cap = cap.clamp(1, UDP_MAX_PAYLOAD);
        Self {
            buf: vec![0u8; cap + 1],
            cap,
        }
    }

    /// 传给 `recv` / `try_recv` 的接收缓冲（长度 `cap + 1`）
    pub fn buffer_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    /// 当前能完整接收的最大数据报长度
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// 结算一次 `recv` 返回值
    ///
    /// 返回 `Some(payload)` 表示数据报完整；返回 `None` 表示数据报超过当前上限，
    /// 缓冲已扩容，**该包已被截断必须丢弃**，调用方继续收下一包即可。
    pub fn accept(&mut self, len: usize) -> Option<&[u8]> {
        debug_assert!(len <= self.buf.len(), "recv 返回值不能超过传入缓冲长度");
        if len <= self.cap {
            return Some(&self.buf[..len]);
        }
        if self.cap < UDP_MAX_PAYLOAD {
            self.cap = (self.cap * 2).min(UDP_MAX_PAYLOAD);
            self.buf = vec![0u8; self.cap + 1];
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket;

    /// 小包不增长；恰好等于上限仍完整；`cap + 1` 才判定为需要扩容并丢弃
    #[test]
    fn accept_keeps_small_datagrams_and_grows_on_boundary() {
        let mut recv = DatagramRecvBuf::new();
        assert_eq!(recv.capacity(), INITIAL_DATAGRAM_CAPACITY);
        assert_eq!(recv.buffer_mut().len(), INITIAL_DATAGRAM_CAPACITY + 1);

        assert!(recv.accept(512).is_some(), "小包应直接完整接收");
        assert!(recv.accept(0).is_some(), "0 字节数据报本身合法");
        assert!(
            recv.accept(INITIAL_DATAGRAM_CAPACITY).is_some(),
            "等于当前上限应完整接收"
        );
        assert!(
            recv.accept(INITIAL_DATAGRAM_CAPACITY + 1).is_none(),
            "超过当前上限要丢弃并扩容"
        );
        assert_eq!(recv.capacity(), INITIAL_DATAGRAM_CAPACITY * 2);
        assert_eq!(recv.buffer_mut().len(), INITIAL_DATAGRAM_CAPACITY * 2 + 1);
        assert!(
            recv.accept(INITIAL_DATAGRAM_CAPACITY + 1).is_some(),
            "扩容后原边界包应能完整接收"
        );
    }

    /// 一路增长到 UDP 最大载荷：最终缓冲比上限多 1，永远不会截断合法载荷
    #[test]
    fn grows_to_max_payload_and_then_accepts_everything() {
        let mut recv = DatagramRecvBuf::new();
        let mut grew = 0;
        while recv.capacity() < UDP_MAX_PAYLOAD {
            let trigger = recv.capacity() + 1;
            assert!(recv.accept(trigger).is_none(), "边界包应触发扩容");
            grew += 1;
        }
        assert_eq!(recv.capacity(), UDP_MAX_PAYLOAD);
        assert_eq!(recv.buffer_mut().len(), UDP_MAX_PAYLOAD + 1);
        assert!(grew <= 6, "从 2 KiB 倍增到 65,507 只需数次扩容");
        assert!(
            recv.accept(UDP_MAX_PAYLOAD).is_some(),
            "最大合法载荷必须完整接收"
        );
        assert!(
            recv.accept(UDP_MAX_PAYLOAD + 1).is_none(),
            "超过最大合法载荷仍不返回载荷"
        );
        assert_eq!(recv.capacity(), UDP_MAX_PAYLOAD, "不应再扩容");
    }

    /// 真实回环 socket：小包完整、边界大包丢弃一次后扩容并完整接收后续载荷
    #[tokio::test]
    async fn loopback_datagrams_are_complete_across_growth() {
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();

        let mut recv = DatagramRecvBuf::new();
        let small = vec![0xA5u8; 512];
        sender.send(&small).await.unwrap();
        let len = receiver.recv(recv.buffer_mut()).await.unwrap();
        assert_eq!(recv.accept(len).unwrap(), small.as_slice());

        // 超过初始上限 2048：第一次读到 len == cap + 1，必须判定丢弃并扩容
        let big = vec![0x5Au8; INITIAL_DATAGRAM_CAPACITY + 1];
        sender.send(&big).await.unwrap();
        let len = receiver.recv(recv.buffer_mut()).await.unwrap();
        assert!(
            recv.accept(len).is_none(),
            "真实截断的数据报必须被识别出来，不能原样放行"
        );
        assert_eq!(recv.capacity(), INITIAL_DATAGRAM_CAPACITY * 2);

        // 扩容后同尺寸重发：完整收到
        sender.send(&big).await.unwrap();
        let len = receiver.recv(recv.buffer_mut()).await.unwrap();
        assert_eq!(recv.accept(len).unwrap(), big.as_slice());
    }
}
