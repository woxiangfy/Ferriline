//! 数据目录维护：完整性检查、每日备份与备份清理。
//!
//! DB 是唯一真相（ADR-004），但风险表里承诺的「每日 + 变更前自动备份」
//! 一直没有实现（full-review F13 时代的遗留）。这里补上最小闭环：
//! 启动做 `PRAGMA integrity_check`，运行期每天用 `VACUUM INTO` 落一份快照，
//! 只保留最近 [`BACKUP_KEEP`] 份。
//!
//! 为什么是 `VACUUM INTO` 而不是拷贝文件：WAL 模式下直接 `cp` 可能拿到
//! 半个事务；`VACUUM INTO` 由一个读事务生成一致快照，且不需要停服。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use super::{Store, now_ms};

/// 备份间隔
const BACKUP_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// 启动后首次检查延迟：避开迁移与承载监听，减少启动期 I/O 争用
const FIRST_DELAY: Duration = Duration::from_secs(60);
/// 后台检查周期（到点才真正备份，不是每小时都备）
const CHECK_INTERVAL: Duration = Duration::from_secs(3600);
/// 保留份数
pub const BACKUP_KEEP: usize = 7;

impl Store {
    /// 完整性检查；返回 `PRAGMA integrity_check` 的原始结论（正常为 `ok`）
    pub async fn integrity_check(&self) -> Result<String> {
        let result: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&self.pool)
            .await
            .context("执行 integrity_check 失败")?;
        Ok(result)
    }

    /// 生成一致性快照，返回备份文件路径
    pub async fn backup_to(&self, dir: &Path) -> Result<PathBuf> {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("创建备份目录失败: {}", dir.display()))?;
        let path = dir.join(format!("frl-{}.db", now_ms() / 1000));
        // VACUUM INTO 只写新文件，同秒重复会失败，这里顺延到下一毫秒
        let mut path = path;
        let mut seq = 1;
        while tokio::fs::try_exists(&path).await.unwrap_or(false) {
            path = dir.join(format!("frl-{}-{seq}.db", now_ms() / 1000));
            seq += 1;
        }
        let escaped = path.to_string_lossy().replace('\'', "''");
        // VACUUM 不支持绑定参数，只能拼接；路径来自 data_dir 且已转义单引号
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("VACUUM INTO '{escaped}'")))
            .execute(&self.pool)
            .await
            .with_context(|| format!("备份到 {} 失败", path.display()))?;
        Ok(path)
    }
}

/// 删除超出保留份数的旧备份；返回删除数量
pub async fn prune(dir: &Path, keep: usize) -> Result<usize> {
    let mut entries = Vec::new();
    let mut reader = match tokio::fs::read_dir(dir).await {
        Ok(reader) => reader,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(err).with_context(|| format!("读取备份目录失败: {}", dir.display()));
        }
    };
    while let Some(entry) = reader.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("db") {
            entries.push(path);
        }
    }
    // 文件名里的时间戳是定长秒数，字典序即时间序
    entries.sort();
    let mut removed = 0;
    if entries.len() > keep {
        for path in &entries[..entries.len() - keep] {
            tokio::fs::remove_file(path).await?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// 后台任务：按日备份，随进程退出而结束
pub async fn run(store: Store, dir: PathBuf, cancel: CancellationToken) {
    tokio::select! {
        _ = cancel.cancelled() => return,
        _ = tokio::time::sleep(FIRST_DELAY) => {}
    }
    let mut ticker = tokio::time::interval(CHECK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }
        if !is_due(&dir).await {
            continue;
        }
        match store.backup_to(&dir).await {
            Ok(path) => {
                let removed = prune(&dir, BACKUP_KEEP).await.unwrap_or_else(|err| {
                    tracing::warn!(error = %format!("{err:#}"), "清理旧备份失败");
                    0
                });
                tracing::info!(path = %path.display(), removed, "数据库已备份");
            }
            // 备份失败不致命：主流程照常，但必须留下可检索的告警
            Err(err) => tracing::warn!(error = %format!("{err:#}"), "数据库备份失败"),
        }
    }
}

/// 最新一份备份是否已超过备份间隔（没有备份也算到期）
async fn is_due(dir: &Path) -> bool {
    let mut reader = match tokio::fs::read_dir(dir).await {
        Ok(reader) => reader,
        // 目录不存在：还没备份过
        Err(_) => return true,
    };
    let mut newest: Option<std::time::SystemTime> = None;
    while let Ok(Some(entry)) = reader.next_entry().await {
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("db") {
            continue;
        }
        if let Ok(modified) = entry.metadata().await.and_then(|meta| meta.modified()) {
            newest = Some(newest.map_or(modified, |current| current.max(modified)));
        }
    }
    match newest {
        None => true,
        Some(time) => time
            .elapsed()
            .map(|age| age >= BACKUP_INTERVAL)
            .unwrap_or(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("frl-backup-test-{}-{seq}", std::process::id()));
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    #[tokio::test]
    async fn integrity_and_backup_roundtrip() {
        let (store, dir) = temp_store().await;
        assert_eq!(store.integrity_check().await.unwrap(), "ok");

        let backup_dir = dir.join("backups");
        let path = store.backup_to(&backup_dir).await.unwrap();
        assert!(path.exists(), "备份文件应存在: {}", path.display());
        // 直接打开备份文件校验：`Store::open` 会新建 frl.db，拿目录验证是假通过
        let copy = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .read_only(true),
            )
            .await
            .unwrap();
        let conclusion: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&copy)
            .await
            .unwrap();
        assert_eq!(conclusion, "ok", "备份文件应通过完整性检查");
        drop(copy);

        // 保留策略：只留最近 keep 份
        for _ in 0..3 {
            store.backup_to(&backup_dir).await.unwrap();
        }
        prune(&backup_dir, 2).await.unwrap();
        let mut count = 0;
        let mut reader = tokio::fs::read_dir(&backup_dir).await.unwrap();
        while let Some(entry) = reader.next_entry().await.unwrap() {
            if entry.path().extension().and_then(|ext| ext.to_str()) == Some("db") {
                count += 1;
            }
        }
        assert_eq!(count, 2, "prune 后应只剩 2 份");

        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
