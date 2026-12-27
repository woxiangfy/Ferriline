//! 本机归属隧道的目标地址解析缓存
//!
//! 远端隧道由客户端解析目标，客户端 `TunnelTable` 已有带 TTL 的解析缓存；本机
//! 归属隧道由服务端自己拨号，早先每次新建 TCP 连接 / UDP 会话都重新查一次系统
//! 解析器。这里补一份同样的缓存，口径与客户端保持一致：TTL 30s、上限 256 条、
//! 按小写 `(host, port)` 缓存、解析失败不缓存（下次连接会重试）。
//!
//! IP 字面量目标经 tokio 的 `ToSocketAddrs` 快速路径直接构造地址，不占缓存条目，
//! 也不走阻塞解析线程池；本缓存只对域名目标产生实际收益。
//! 全服务端共享一份（挂在 `Supervisor` 上，由各本机隧道共享），避免每隧道各建
//! 一份导致同目标重复解析和内存随隧道数放大。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

/// 解析缓存有效期（与客户端 `DnsCache` 的 `DNS_TTL` 同口径）
const DNS_TTL: Duration = Duration::from_secs(30);
/// 缓存条目上限（与客户端同一口径：超过时先清过期项，仍满则整体清空）
const DNS_CACHE_MAX: usize = 256;

/// 目标地址解析缓存（`host:port → SocketAddr 列表`，带 TTL）
pub(crate) struct ResolveCache {
    entries: StdMutex<HashMap<(String, u16), DnsEntry>>,
    ttl: Duration,
    max: usize,
}

struct DnsEntry {
    addrs: Arc<[SocketAddr]>,
    expires_at: Instant,
}

impl ResolveCache {
    pub(crate) fn new() -> Self {
        Self::with_limits(DNS_TTL, DNS_CACHE_MAX)
    }

    fn with_limits(ttl: Duration, max: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            ttl,
            max,
        }
    }

    /// 解析目标地址（带 TTL 缓存）
    ///
    /// 解析失败与空结果不写缓存，调用方随后重试会重新查询；查询在锁外 await，
    /// 不会阻塞其它目标命中缓存。
    pub(crate) async fn resolve(
        &self,
        host: &str,
        port: u16,
    ) -> std::io::Result<Arc<[SocketAddr]>> {
        let key = (host.to_ascii_lowercase(), port);
        {
            let map = self.entries.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(entry) = map.get(&key)
                && Instant::now() < entry.expires_at
            {
                return Ok(Arc::clone(&entry.addrs));
            }
        }
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("目标 {host}:{port} 没有可用地址"),
            ));
        }
        let addrs: Arc<[SocketAddr]> = addrs.into();
        {
            let mut map = self.entries.lock().unwrap_or_else(|err| err.into_inner());
            if map.len() >= self.max {
                let now = Instant::now();
                map.retain(|_, entry| entry.expires_at > now);
                if map.len() >= self.max {
                    map.clear();
                }
            }
            map.insert(
                key,
                DnsEntry {
                    addrs: Arc::clone(&addrs),
                    expires_at: Instant::now() + self.ttl,
                },
            );
        }
        Ok(addrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_numbered(addr: &SocketAddr) -> bool {
        addr.ip().is_loopback()
    }

    /// 命中共用同一次解析结果；TTL 过期后重新解析并替换
    #[tokio::test]
    async fn hits_share_resolved_addrs_and_expire_after_ttl() {
        let cache = ResolveCache::with_limits(Duration::from_millis(30), DNS_CACHE_MAX);
        let first = cache.resolve("127.0.0.1", 8080).await.unwrap();
        assert!(first.iter().all(is_numbered));
        let second = cache.resolve("127.0.0.1", 8080).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "TTL 内同一目标应命中缓存并复用同一份地址列表"
        );

        tokio::time::sleep(Duration::from_millis(45)).await;
        let expired = cache.resolve("127.0.0.1", 8080).await.unwrap();
        assert!(
            !Arc::ptr_eq(&first, &expired),
            "TTL 过期后应重新解析，不能一直复用旧结果"
        );
    }

    /// 主机名大小写归一、端口不同互不串用
    #[tokio::test]
    async fn key_is_case_insensitive_and_port_specific() {
        let cache = ResolveCache::new();
        let upper = cache.resolve("LOCALHOST", 18080).await.unwrap();
        let lower = cache.resolve("localhost", 18080).await.unwrap();
        assert!(
            Arc::ptr_eq(&upper, &lower),
            "主机名大小写不同应命中同一缓存条目"
        );
        let other_port = cache.resolve("localhost", 18081).await.unwrap();
        assert!(
            !Arc::ptr_eq(&upper, &other_port),
            "端口不同不能复用同一地址列表"
        );
        assert!(
            other_port.iter().all(|addr| addr.port() == 18081),
            "解析结果端口应为查询端口"
        );
    }

    /// 条目超过上限时淘汰旧项（先清过期，仍满整体清空），容量不会无限增长
    #[tokio::test]
    async fn cache_stays_bounded_and_clears_when_full() {
        let cache = ResolveCache::with_limits(Duration::from_secs(60), 2);
        cache.resolve("127.0.0.1", 19001).await.unwrap();
        cache.resolve("127.0.0.1", 19002).await.unwrap();
        assert_eq!(cache.entries.lock().unwrap().len(), 2);
        cache.resolve("127.0.0.1", 19003).await.unwrap();
        let map = cache.entries.lock().unwrap();
        assert!(
            map.len() <= 2,
            "满载后不得继续增长（实际 {} 条）",
            map.len()
        );
    }

    /// 解析失败不写缓存
    #[tokio::test]
    async fn failed_lookup_is_not_cached() {
        let cache = ResolveCache::new();
        // 含 NUL 的主机名在构造解析请求时立即失败，不依赖外部 DNS
        let result = cache.resolve("bad\0host", 80).await;
        assert!(result.is_err(), "含 NUL 的非法主机名应解析失败");
        assert!(
            cache.entries.lock().unwrap().is_empty(),
            "解析失败不能占用缓存条目"
        );
    }
}
