//! 存储层单测：CRUD、冲突、令牌轮换与导出导入。
//!
//! 按主题拆子模块（客户端、设置、审计、接入点、隧道、连接日志、流量、快照、定时规则），
//! 共享夹具 `temp_store` 留在本文件。

use super::Store;

async fn temp_store() -> (Store, std::path::PathBuf) {
    // 同一进程内并行跑用例，目录名必须唯一
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "frl-store-test-{}-{}-{}",
        std::process::id(),
        seq,
        nanos
    ));
    let store = Store::open(&dir).await.expect("打开测试库");
    (store, dir)
}

mod api_tokens;
mod audit;
mod clients;
mod endpoints;
mod logs;
mod schedules;
mod settings;
mod snapshots;
mod traffic;
mod tunnels;
