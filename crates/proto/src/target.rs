//! 目标可达性判定的统一口径。
//!
//! 客户端连内网目标（`client/session/data.rs`）与服务端连本机目标
//! （`server/tunnel/local.rs`）都要回答同一个问题：**这次连接失败算不算「目标不可达」
//! 的证据**。两处各写一份判定时，改一端不会报错，只会让管理面上的健康状态在两种
//! 部署形态下口径不一致，所以放在协议层。
//!
//! 只认网络层证据：拒绝 / 主机不可达 / 网络不可达 / 超时。本地资源错误（fd 耗尽、
//! 地址不可用）与被测目标无关；连接建立之后的 RST/EOF 也不属于「能不能连上」。

use std::io::Error;

/// 连接目标的失败是否构成「目标不可达」的证据
pub fn counts_as_unreachable(err: &Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn only_network_errors_are_evidence() {
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
            ErrorKind::TimedOut,
        ] {
            assert!(
                counts_as_unreachable(&Error::from(kind)),
                "{kind:?} 应算证据"
            );
        }
        // 本地资源错误与「目标能不能连上」无关，不能拿来判死一条隧道
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::AddrNotAvailable,
            ErrorKind::ConnectionReset,
            ErrorKind::UnexpectedEof,
        ] {
            assert!(
                !counts_as_unreachable(&Error::from(kind)),
                "{kind:?} 不该算证据"
            );
        }
    }
}
