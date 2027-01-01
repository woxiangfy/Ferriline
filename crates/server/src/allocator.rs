//! 公网端口分配器（ADR-003）。
//!
//! 端口归服务端所有：显式指定需落在区间内且不在保留集合里；
//! 未指定则从区间起点扫描，跳过已占用（DB）、保留（设置项）与系统已占用（bind 试探）。
//!
//! bind 试探只能降低碰撞概率，不能消除竞态（试探后释放、真正监听在 supervisor 里发生）；
//! 最终一致性由 `UNIQUE(kind, public_port)` 与 supervisor 的 `state=error` 兜底。

use std::collections::HashSet;

use anyhow::{Result, bail};

use crate::store::Store;
use crate::store::settings::keys;

/// 区间默认起点
pub const DEFAULT_RANGE_START: u16 = 10_000;
/// 区间默认终点
pub const DEFAULT_RANGE_END: u16 = 20_000;

/// 端口区间与保留端口
#[derive(Debug, Clone)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
    pub reserved: HashSet<u16>,
}

impl Default for PortRange {
    fn default() -> Self {
        Self {
            start: DEFAULT_RANGE_START,
            end: DEFAULT_RANGE_END,
            reserved: HashSet::new(),
        }
    }
}

impl PortRange {
    /// 从设置项读取（`port_range_start` / `port_range_end` / `port_range_reserved`）
    pub async fn load(store: &Store) -> Result<Self> {
        let start = store
            .setting_i64(keys::PORT_RANGE_START, DEFAULT_RANGE_START as i64)
            .await?;
        let end = store
            .setting_i64(keys::PORT_RANGE_END, DEFAULT_RANGE_END as i64)
            .await?;
        let start =
            u16::try_from(start).map_err(|_| anyhow::anyhow!("{} 非法", keys::PORT_RANGE_START))?;
        let end =
            u16::try_from(end).map_err(|_| anyhow::anyhow!("{} 非法", keys::PORT_RANGE_END))?;
        if start == 0 || start > end {
            bail!("端口区间非法: {start}-{end}（要求 0 < start <= end）");
        }
        let mut reserved = HashSet::new();
        if let Some(text) = store.setting(keys::PORT_RANGE_RESERVED).await? {
            for item in text.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let port: u16 = item
                    .parse()
                    .map_err(|_| anyhow::anyhow!("保留端口非法: {item}"))?;
                reserved.insert(port);
            }
        }
        Ok(Self {
            start,
            end,
            reserved,
        })
    }

    /// 校验显式指定的端口
    pub fn check_explicit(&self, port: u16) -> Result<()> {
        if port == 0 {
            bail!("对外端口不能为 0");
        }
        if port < self.start || port > self.end {
            bail!(
                "对外端口 {port} 不在允许区间 {}-{} 内",
                self.start,
                self.end
            );
        }
        if self.reserved.contains(&port) {
            bail!("对外端口 {port} 属于保留端口");
        }
        Ok(())
    }
}

/// 分配一个可用端口
pub async fn allocate(store: &Store, kind: &str, range: &PortRange) -> Result<u16> {
    let used: HashSet<u16> = store.used_ports(kind).await?.into_iter().collect();
    for port in range.start..=range.end {
        if used.contains(&port) || range.reserved.contains(&port) {
            continue;
        }
        if probe_bind(kind, port).await {
            return Ok(port);
        }
    }
    bail!(
        "端口区间 {}-{} 内没有可用端口（{}）",
        range.start,
        range.end,
        kind
    )
}

/// 端口区间内没有可用端口（管理面映射为 409）
#[derive(Debug)]
pub struct PortUnavailable(pub String);

impl std::fmt::Display for PortUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortUnavailable {}

/// 新建隧道的入参（策略校验由调用方完成）
pub struct NewTunnel<'a> {
    pub client_id: i64,
    pub name: &'a str,
    pub kind: &'a str,
    pub public_port: Option<u16>,
    pub sni_host: &'a str,
    pub target_host: &'a str,
    pub target_port: u16,
    pub allow_cidrs: &'a str,
    pub deny_cidrs: &'a str,
    pub allow_countries: &'a str,
    pub deny_countries: &'a str,
    pub rate_kbps: i64,
    /// 隧道级并发连接上限（0 = 不限）
    pub max_conns: i64,
    /// 拒绝连接入表三态：-1 跟随全局 / 0 强制不记 / 1 强制记录
    pub log_denied: i64,
    /// `none` / `v1` / `v2`（仅 tcp、sni 有效）
    pub proxy_proto: &'a str,
    /// 域名隧道协议：tls / http / both；`None` 按默认（sni = both，其余 = tls）
    pub protocol: Option<&'a str>,
}

/// 隧道创建入口：把「分配端口」与「写库」收进同一临界区
///
/// CLI 与管理面共用这一段，避免两边各持一把锁（或干脆没锁）导致的端口竞态。
/// 进程间仍由 `UNIQUE(kind, public_port)` 兜底。
#[derive(Clone, Default)]
pub struct TunnelWriter {
    lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl TunnelWriter {
    /// 返回 `(隧道 id, 对外端口)`
    pub async fn create(&self, store: &Store, new: NewTunnel<'_>) -> Result<(i64, u16)> {
        let range = PortRange::load(store).await?;
        let _guard = self.lock.lock().await;
        if new.kind == "sni" && new.public_port.is_none() {
            // SNI 的价值就在于「多条隧道共用 443」，端口必须由人来定
            anyhow::bail!("sni 隧道必须显式指定公网端口（通常是 443）");
        }
        let port = match new.public_port {
            Some(port) => {
                range.check_explicit(port)?;
                port
            }
            None => allocate(store, new.kind, &range)
                .await
                .map_err(|err| anyhow::Error::new(PortUnavailable(err.to_string())))?,
        };
        let id = store
            .add_tunnel_full(crate::store::TunnelSpec {
                client_id: new.client_id,
                name: new.name,
                kind: new.kind,
                public_port: port,
                sni_host: new.sni_host,
                target_host: new.target_host,
                target_port: new.target_port,
                allow_cidrs: new.allow_cidrs,
                deny_cidrs: new.deny_cidrs,
                allow_countries: new.allow_countries,
                deny_countries: new.deny_countries,
                rate_kbps: new.rate_kbps,
                max_conns: new.max_conns,
                log_denied: new.log_denied,
                proxy_proto: new.proxy_proto,
                protocol: new.protocol,
            })
            .await?;
        Ok((id, port))
    }

    /// 更新隧道：与 [`TunnelWriter::create`] 共用同一把锁
    ///
    /// 改 `public_port` 时不进临界区，会和并发的自动分配抢到同一个空闲端口
    /// （`allocate` 先查已占用、再 bind 试探，两步之间没有互斥）。
    pub async fn update(
        &self,
        store: &Store,
        id: i64,
        patch: crate::store::TunnelPatch<'_>,
    ) -> Result<bool> {
        let _guard = self.lock.lock().await;
        store.patch_tunnel(id, patch).await
    }
}

/// 试探端口是否可绑定（绑定成功即释放，留给 supervisor 真正监听）
///
/// 与真实监听共用 [`crate::bind`] 的隧道绑定（`[::]` 双栈优先、IPv6 不可用回退
/// `0.0.0.0`）：探测绑得上的端口，真正监听时也必须绑得上。
async fn probe_bind(kind: &str, port: u16) -> bool {
    match kind {
        "tcp" => crate::bind::bind_tunnel_tcp(port).is_ok(),
        "udp" => crate::bind::bind_tunnel_udp(port).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_port_rules() {
        let range = PortRange {
            start: 10_000,
            end: 10_010,
            reserved: HashSet::from([10_005]),
        };
        assert!(range.check_explicit(10_000).is_ok());
        assert!(range.check_explicit(10_010).is_ok());
        assert!(range.check_explicit(9_999).is_err());
        assert!(range.check_explicit(10_005).is_err());
        assert!(range.check_explicit(0).is_err());
    }

    #[tokio::test]
    async fn allocate_skips_used_and_reserved() {
        let dir = std::env::temp_dir().join(format!(
            "frl-alloc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let store = Store::open(&dir).await.unwrap();
        let (client_id, _) = store.add_client("c1", None, None, None).await.unwrap();

        // 把一个端口写进 DB，分配器必须跳过它
        store
            .add_tunnel(client_id, "t1", "tcp", 33_001, "127.0.0.1", 80)
            .await
            .unwrap();
        let range = PortRange {
            start: 33_001,
            end: 33_003,
            reserved: HashSet::from([33_002]),
        };
        let port = allocate(&store, "tcp", &range).await.unwrap();
        assert_eq!(port, 33_003);

        let full = PortRange {
            start: 33_001,
            end: 33_002,
            reserved: HashSet::from([33_002]),
        };
        assert!(allocate(&store, "tcp", &full).await.is_err());

        let _ = std::fs::remove_dir_all(dir);
    }
}
