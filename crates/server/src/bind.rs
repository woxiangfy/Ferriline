//! 公网监听套接字：统一的 IPv4 / IPv6 双栈语义。
//!
//! 公网隧道端口（TCP / UDP / 域名共享端口）、接入点监听、管理面与端口分配探测都走
//! 这里，不再各写 `0.0.0.0:{port}`（纯 IPv6 部署无法绑定）：
//!
//! - 通配 `[::]` 显式关掉 `IPV6_V6ONLY`（`only_v6(false)`），同一端口同时接 IPv4，
//!   不依赖系统的 `net.ipv6.bindv6only` 默认值；
//! - 双栈 socket 上的 IPv4 对端以 `::ffff:a.b.c.d` 出现，[`canonical_peer`] 在入口统一
//!   归一成 v4：连接日志、PROXY 地址块与每 IP 计数看到的仍是原来的 v4 形状；
//! - 隧道公网端口默认按「`[::]` 双栈 → 系统未启用 IPv6 时退回 `0.0.0.0`」绑定，
//!   探测与实际监听调用同一函数，避免「探测能绑、正式绑不上」。

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::{TcpListener, UdpSocket};

/// 隧道公网端口 accept 队列长度（沿用原 `tcp.rs` 的取值）
pub(crate) const TUNNEL_BACKLOG: i32 = 16_384;
/// 接入点 / 管理面等长连接服务的 accept 队列长度（与 tokio 默认一致）
pub(crate) const SERVICE_BACKLOG: i32 = 1024;

/// 隧道公网端口的候选绑定地址（按顺序尝试）：先 `[::]` 双栈，系统没有 IPv6 栈时退回 `0.0.0.0`
const TUNNEL_BIND_IPS: [IpAddr; 2] = [
    IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
];

/// 把 v4-mapped IPv6 对端（双栈监听下 IPv4 访客的形式）归一成普通 IPv4 地址。
///
/// 归一后：连接日志里还是 `127.0.0.1`；PROXY 地址块仍按 v4 编码（v6 会写 16 字节块
/// 并置 IPv6 标记位）；每 IP 计数不会把同一访客拆成 `a.b.c.d` 与 `::ffff:a.b.c.d` 两份。
/// 只用于「对端来源」语义；UDP 回包必须用 accept / recv_from 返回的原始地址发送。
pub(crate) fn canonical_peer(peer: SocketAddr) -> SocketAddr {
    SocketAddr::new(peer.ip().to_canonical(), peer.port())
}

fn domain_of(addr: SocketAddr) -> Domain {
    match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    }
}

/// 新建非阻塞 socket 并完成 bind；通配 `[::]` 打开双栈
fn bind_socket(addr: SocketAddr, ty: Type, protocol: Protocol) -> io::Result<Socket> {
    let socket = Socket::new(domain_of(addr), ty, Some(protocol))?;
    // 与 tokio / mio 的 `bind` 对齐：Unix 上监听 socket 打开 SO_REUSEADDR，重启服务
    // （旧连接还在 TIME_WAIT / 优雅退出后立即重绑）才能立刻重新绑定同一端口；
    // Windows 不设（其 SO_REUSEADDR 语义是允许抢占端口，反而危险）。
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if let SocketAddr::V6(v6) = addr
        && v6.ip().is_unspecified()
    {
        socket.set_only_v6(false)?;
    }
    socket.bind(&SockAddr::from(addr))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// 绑定 TCP 监听（`[::]` 自动双栈）
pub(crate) fn tcp_listener(addr: SocketAddr, backlog: i32) -> io::Result<TcpListener> {
    let socket = bind_socket(addr, Type::STREAM, Protocol::TCP)?;
    socket.listen(backlog)?;
    let listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(listener)
}

/// 绑定 UDP 监听（`[::]` 自动双栈）
pub(crate) fn udp_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = bind_socket(addr, Type::DGRAM, Protocol::UDP)?;
    let socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(socket)
}

/// 这个 IPv6 绑定失败是否值得回退到 `0.0.0.0`。
///
/// 端口被占 / 无权限是真实错误（回退只会给出误导性结论）；其余失败（地址族不支持、
/// IPv6 被内核禁用等）在目标平台上没有稳定的 `ErrorKind` 对应项，统一按「IPv6 不可用」
/// 回退，由 `0.0.0.0` 的结果给出最终结论。
fn should_fallback_v4(err: &io::Error) -> bool {
    !matches!(
        err.kind(),
        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
    )
}

fn tunnel_bind<T>(
    port: u16,
    bind: impl Fn(SocketAddr) -> io::Result<T>,
) -> io::Result<(T, SocketAddr)> {
    let v6_addr = SocketAddr::new(TUNNEL_BIND_IPS[0], port);
    match bind(v6_addr) {
        Ok(bound) => Ok((bound, v6_addr)),
        Err(v6_err) if should_fallback_v4(&v6_err) => {
            let v4_addr = SocketAddr::new(TUNNEL_BIND_IPS[1], port);
            match bind(v4_addr) {
                Ok(bound) => {
                    tracing::info!(
                        port,
                        error = %v6_err,
                        "IPv6 监听不可用，已回退 IPv4 绑定（0.0.0.0）"
                    );
                    Ok((bound, v4_addr))
                }
                Err(v4_err) => Err(io::Error::new(
                    v4_err.kind(),
                    format!(
                        "绑定 [::]:{port} 失败（{v6_err}）；绑定 0.0.0.0:{port} 失败（{v4_err}）"
                    ),
                )),
            }
        }
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("绑定 [::]:{port} 失败（{err}）"),
        )),
    }
}

/// 绑定一条隧道公网 TCP 端口：`[::]` 双栈优先，系统无 IPv6 时回退 `0.0.0.0`。
pub(crate) fn bind_tunnel_tcp(port: u16) -> io::Result<TcpListener> {
    tunnel_bind(port, |addr| tcp_listener(addr, TUNNEL_BACKLOG)).map(|(listener, _)| listener)
}

/// 绑定一条隧道公网 UDP 端口：`[::]` 双栈优先，系统无 IPv6 时回退 `0.0.0.0`。
pub(crate) fn bind_tunnel_udp(port: u16) -> io::Result<UdpSocket> {
    tunnel_bind(port, udp_socket).map(|(socket, _)| socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_peer_normalizes_v4_mapped_only() {
        let mapped: SocketAddr = "[::ffff:203.0.113.9]:4242".parse().unwrap();
        assert_eq!(canonical_peer(mapped), "203.0.113.9:4242".parse().unwrap());
        let v6: SocketAddr = "[2001:db8::1]:4242".parse().unwrap();
        assert_eq!(canonical_peer(v6), v6);
        let v4: SocketAddr = "203.0.113.9:4242".parse().unwrap();
        assert_eq!(canonical_peer(v4), v4);
    }

    /// 通配 `[::]` 绑定后，IPv4 访客经 127.0.0.1 能连上，且 accept 的对端被归一成 v4
    #[tokio::test]
    async fn dual_stack_listener_accepts_ipv4_and_canonicalizes_peer() {
        let Ok(listener) = tcp_listener("[::]:0".parse().unwrap(), SERVICE_BACKLOG) else {
            // 运行环境没有 IPv6 栈：跳过（回退逻辑由 bind_tunnel_tcp 覆盖）
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let client =
            tokio::spawn(async move { tokio::net::TcpStream::connect(("127.0.0.1", port)).await });
        let (socket, peer) = listener.accept().await.expect("双栈监听应接受 IPv4 连接");
        drop(socket);
        assert!(client.await.unwrap().is_ok());
        assert_eq!(
            canonical_peer(peer),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), peer.port())
        );
    }

    /// 隧道端口绑定：返回的监听能按回退前的规则正常工作（环境支持时就是双栈）
    #[tokio::test]
    async fn tunnel_bind_supports_ipv4_loopback() {
        let listener = bind_tunnel_tcp(0).expect("应能绑定临时端口");
        let port = listener.local_addr().unwrap().port();
        let client =
            tokio::spawn(async move { tokio::net::TcpStream::connect(("127.0.0.1", port)).await });
        let (socket, peer) = listener.accept().await.expect("应接受 IPv4 回环连接");
        drop(socket);
        assert!(client.await.unwrap().is_ok());
        assert!(
            canonical_peer(peer).is_ipv4(),
            "IPv4 访客的 peer 必须归一成 v4"
        );
    }

    /// 旧监听关闭但已接受的连接仍存活时，同端口必须能立刻重绑（Unix 上靠 SO_REUSEADDR）
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_rebind_same_port_while_old_connection_alive() {
        let listener =
            tcp_listener("127.0.0.1:0".parse().unwrap(), SERVICE_BACKLOG).expect("首次绑定应成功");
        let port = listener.local_addr().unwrap().port();
        let client =
            tokio::spawn(async move { tokio::net::TcpStream::connect(("127.0.0.1", port)).await });
        let (stream, _peer) = listener.accept().await.expect("应接受连接");
        drop(listener);
        // 已接受连接仍占本地端口：没有 SO_REUSEADDR 时这里在 Linux 上会 EADDRINUSE
        let rebound = tcp_listener(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SERVICE_BACKLOG,
        )
        .expect("关闭旧监听后应立即能重绑同一端口");
        drop((rebound, stream, client.await.unwrap()));
    }

    #[tokio::test]
    async fn tunnel_udp_v4_fallback_roundtrip() {
        let Some(v6_fail) = udp_socket("[::]:0".parse().unwrap()).err() else {
            return; // 环境支持 IPv6：不需要回退路径
        };
        let _ = v6_fail;
        let socket = bind_tunnel_udp(0).expect("IPv6 不可用时应回退到 IPv4 绑定");
        assert!(socket.local_addr().unwrap().is_ipv4());
    }
}
