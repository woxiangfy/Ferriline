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

/// 当前二进制内置的最大迁移版本（`migrations/` 里最高的那一个）
pub fn builtin_schema_version() -> i64 {
    super::MIGRATOR
        .migrations
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0)
}

/// 以只读方式校验一个数据库文件；返回 `PRAGMA integrity_check` 的结论
pub async fn integrity_of(path: &Path) -> Result<String> {
    let pool = open_read_only(path).await?;
    let conclusion: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .with_context(|| format!("校验 {} 失败", path.display()))?;
    pool.close().await;
    Ok(conclusion)
}

/// 备份文件里的 schema 版本（`_sqlx_migrations` 的最大 version）；无该表视为 0
pub async fn schema_version_of(path: &Path) -> Result<i64> {
    let pool = open_read_only(path).await?;
    let version: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .with_context(|| {
            format!(
                "读取 {} 的迁移版本失败（可能不是 frl 数据库）",
                path.display()
            )
        })?;
    pool.close().await;
    Ok(version)
}

async fn open_read_only(path: &Path) -> Result<sqlx::SqlitePool> {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .read_only(true),
        )
        .await
        .with_context(|| format!("打开数据库失败: {}", path.display()))
}

/// 用备份覆盖数据目录下的 `frl.db`
///
/// 顺序刻意是「先校验副本、再动现网库」：宁可在覆盖之前失败，也不要把仅存的
/// 一份可用库删掉之后才发现备份是坏的。调用方必须保证服务端已停止——运行中的
/// 进程持着连接，覆盖后会出现「进程用旧句柄、磁盘是新文件」的分裂状态。
///
/// `version > 内置版本` 时拒绝：迁移只增不改，旧二进制遇到新 schema 会缺列，
/// 表现为各种离奇的 `no such column`，远不如在这里直接拦住。
pub async fn restore_from(backup: &Path, data_dir: &Path, force: bool) -> Result<PathBuf> {
    let meta = tokio::fs::metadata(backup)
        .await
        .with_context(|| format!("读取备份失败: {}", backup.display()))?;
    if !meta.is_file() {
        anyhow::bail!("备份路径不是文件: {}", backup.display());
    }

    let target = data_dir.join("frl.db");
    if tokio::fs::try_exists(&target).await.unwrap_or(false) && !force {
        anyhow::bail!(
            "目标数据库已存在：{}。确认覆盖请加 --force（服务端必须先停止）",
            target.display()
        );
    }

    let version = schema_version_of(backup).await?;
    let builtin = builtin_schema_version();
    if version > builtin {
        anyhow::bail!(
            "备份的 schema 版本是 {version}，本二进制只到 {builtin}：降级恢复会缺列，\
             请换用同版本或更新的二进制来恢复"
        );
    }

    tokio::fs::create_dir_all(data_dir)
        .await
        .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;
    let staging = data_dir.join("frl.db.restoring");
    tokio::fs::copy(backup, &staging)
        .await
        .with_context(|| format!("复制备份到暂存文件失败: {}", staging.display()))?;

    // 校验暂存副本：这一步失败就原样收场，现网库一根手指都没碰
    let conclusion = match integrity_of(&staging).await {
        Ok(conclusion) => conclusion,
        Err(err) => {
            let _ = tokio::fs::remove_file(&staging).await;
            return Err(err);
        }
    };
    if !conclusion.eq_ignore_ascii_case("ok") {
        let _ = tokio::fs::remove_file(&staging).await;
        anyhow::bail!("备份未通过完整性检查（{conclusion}），已放弃恢复，现网库未被改动");
    }

    // WAL/SHM 是旧库的旁文件，留着会让新库读到旧的未提交页
    for suffix in ["-wal", "-shm"] {
        let side = data_dir.join(format!("frl.db{suffix}"));
        if tokio::fs::try_exists(&side).await.unwrap_or(false) {
            tokio::fs::remove_file(&side)
                .await
                .with_context(|| format!("删除旁文件失败: {}", side.display()))?;
        }
    }
    if tokio::fs::try_exists(&target).await.unwrap_or(false) {
        tokio::fs::remove_file(&target)
            .await
            .with_context(|| format!("删除旧数据库失败: {}", target.display()))?;
    }
    tokio::fs::rename(&staging, &target)
        .await
        .with_context(|| format!("替换数据库失败: {}", target.display()))?;
    Ok(target)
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
        // 目录名带时间戳：只用 pid + 序号时，Windows 复用 pid 会让上一轮（甚至上一版
        // 二进制）留下的库被当成新库打开，旧 schema 直接让整组用例失败
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-backup-test-{}-{seq}-{stamp}",
            std::process::id()
        ));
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

    /// 恢复演练：备份里写进去的客户端，恢复后必须还在
    ///
    /// 「有备份」和「备份能恢复」是两件事，没有第二条用例之前，前者只是心理安慰。
    #[tokio::test]
    async fn restore_brings_the_data_back() {
        let (store, dir) = temp_store().await;
        let (id, _token) = store
            .add_client("restore-me", None, None, None)
            .await
            .unwrap();

        let backup = store.backup_to(&dir.join("backups")).await.unwrap();
        assert_eq!(
            schema_version_of(&backup).await.unwrap(),
            builtin_schema_version(),
            "备份里的迁移版本应与内置版本一致"
        );
        drop(store);

        let target = dir.join("restored");
        let restored = restore_from(&backup, &target, false).await.unwrap();
        assert!(restored.exists(), "恢复后的数据库应存在");

        let reopened = Store::open(&target).await.unwrap();
        let clients = reopened.clients().await.unwrap();
        assert!(
            clients.iter().any(|client| client.id == id),
            "恢复后应找回备份时刻的客户端 #{id}"
        );
        assert_eq!(reopened.integrity_check().await.unwrap(), "ok");

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// 不加 --force 时绝不能覆盖已有库：这条是「恢复」变「数据全丢」的唯一开关
    #[tokio::test]
    async fn refuses_to_overwrite_without_force() {
        let (store, dir) = temp_store().await;
        let backup = store.backup_to(&dir.join("backups")).await.unwrap();

        let err = restore_from(&backup, &dir, false)
            .await
            .expect_err("目标已存在且未加 --force，应当拒绝");
        assert!(
            format!("{err}").contains("--force"),
            "拒绝信息要告诉运维怎么继续: {err}"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    /// 备份来自更新版本时必须拦住：迁移只增不改，降级恢复会缺列
    #[tokio::test]
    async fn refuses_a_backup_from_a_newer_schema() {
        let (store, dir) = temp_store().await;
        let future = builtin_schema_version() + 1;
        {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("frl.db")),
                )
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                   (version, description, success, checksum, execution_time)
                 VALUES (?, 'future-migration', 1, x'00', 0)",
            )
            .bind(future)
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }
        let path = store.backup_to(&dir.join("backups")).await.unwrap();
        drop(store);

        let err = restore_from(&path, &dir.join("downgrade"), false)
            .await
            .expect_err("备份版本更高，应当拒绝恢复");
        assert!(
            format!("{err}").contains("降级"),
            "报错要点明降级风险: {err}"
        );

        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
