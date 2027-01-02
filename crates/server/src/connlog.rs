//! 连接日志批量落盘。
//!
//! 数据面每条连接结束都会产生一条记录；直接同步写库会把 SQLite 变成吞吐瓶颈，
//! 因此走「三通道有界队列 + 批量提交」：按 `denied / failed / ok` 分道、各自容量与
//! 头丢（满时丢最旧、保留最近现场），每 200 条或每 500ms 落盘。所有未入库路径
//! （队列满 / 写任务已退出 / 写库失败）按类别与原因计入 `frl_connlog_dropped_*`，
//! 绝不阻塞转发路径。存储边界由两道闸控制：
//! `log_retention_days`（默认 3 天）与 `log_max_rows`（默认 200 万行，0 为不限）；
//! 分批删除由后台维护任务统一调度（`maintenance.rs`），本模块提供 [`prune_expired`]。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::metrics::{ConnLogClass, ConnLogDropReason};
use crate::store::settings::keys;
use crate::store::{ConnLogEntry, STAGE_DENIED, Store, now_ms};

/// 三通道容量：`denied / failed / ok`
const CAPACITY_DENIED: usize = 4096;
const CAPACITY_FAILED: usize = 2048;
const CAPACITY_OK: usize = 8192;
const CAPACITIES: [usize; 3] = [CAPACITY_DENIED, CAPACITY_FAILED, CAPACITY_OK];
/// 单批最多写入条数（200 行 × 9 列 = 1,800 个绑定参数，远低于 SQLite 上限）
const BATCH_MAX: usize = 200;
/// 刷盘最长间隔
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
/// 同类告警的最小间隔：逐条 warn 会把日志打爆，反而放大拥塞
const WARN_INTERVAL_MS: i64 = 10_000;
/// 每类最近一次「队列满」告警的时间戳（按类隔离，避免一类刷屏压掉别类首报）
static LAST_QUEUE_FULL_WARN_MS: [AtomicI64; 3] = [const { AtomicI64::new(0) }; 3];
/// 每类最近一次「写库失败」告警的时间戳
static LAST_WRITE_FAILED_WARN_MS: [AtomicI64; 3] = [const { AtomicI64::new(0) }; 3];
/// 保留期默认天数
///
/// 连接日志是「每连接一行」，体积由连接速率决定而非天数；3 天足以覆盖排障窗口，
/// 更长的历史趋势应交给聚合表或 Prometheus，而不是堆原始明细。
const DEFAULT_RETENTION_DAYS: i64 = 3;
/// 行数上限默认值（0 表示不限制）
const DEFAULT_MAX_ROWS: i64 = 2_000_000;
/// 审计保留期（设计文档 8.8：180 天，不受连接日志保留期影响）
const AUDIT_RETENTION_DAYS: i64 = 180;
/// 命令记录保留期（固定 30 天，不受连接日志保留期影响）
const COMMAND_RETENTION_DAYS: i64 = 30;

/// 单通道状态：`closed` 与入队必须在同一把锁内检查/修改
struct ChannelState {
    closed: bool,
    queue: VecDeque<ConnLogEntry>,
}

/// 一个类别的有界队列
struct Channel {
    cap: usize,
    /// 达到该长度即唤醒写任务（生产为 200；小容量测试为 min(200, cap)）
    threshold: usize,
    state: Mutex<ChannelState>,
}

impl Channel {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            threshold: BATCH_MAX.min(cap.max(1)),
            state: Mutex::new(ChannelState {
                closed: false,
                queue: VecDeque::with_capacity(cap),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChannelState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn len(&self) -> usize {
        self.lock().queue.len()
    }

    fn mark_closed(&self) {
        self.lock().closed = true;
    }

    /// 需要时才取：队列不足 `min_len` 条返回空
    fn take_up_to(&self, max: usize, min_len: usize) -> Vec<ConnLogEntry> {
        let mut state = self.lock();
        if state.queue.len() < min_len {
            return Vec::new();
        }
        let n = state.queue.len().min(max);
        let mut batch = Vec::with_capacity(n);
        for _ in 0..n {
            if let Some(entry) = state.queue.pop_front() {
                batch.push(entry);
            }
        }
        batch
    }

    fn take_batch(&self, max: usize) -> Vec<ConnLogEntry> {
        self.take_up_to(max, 1)
    }
}

/// 写任务与所有 `ConnLogger` 克隆共享的状态
struct Shared {
    channels: [Channel; 3],
    notify: Notify,
}

impl Shared {
    fn new(caps: [usize; 3]) -> Self {
        Self {
            channels: std::array::from_fn(|index| Channel::new(caps[index])),
            notify: Notify::new(),
        }
    }

    fn has_over_threshold(&self) -> bool {
        self.channels
            .iter()
            .any(|channel| channel.len() >= channel.threshold)
    }

    fn close_all(&self) {
        for channel in &self.channels {
            channel.mark_closed();
        }
    }
}

/// 连接日志写入句柄（克隆共享同一组队列）
///
/// `inner == None` 仅用于 [`ConnLogger::for_test`]：单测静默丢弃，不进入任何队列与指标。
#[derive(Clone)]
pub struct ConnLogger {
    inner: Option<Arc<Shared>>,
}

impl ConnLogger {
    /// 启动批量刷盘任务（清理另由 `maintenance` 调度，避免挤占写任务轮询）
    pub fn start(store: Store, cancel: CancellationToken) -> Self {
        let shared = Arc::new(Shared::new(CAPACITIES));
        tokio::spawn(writer_loop(store, Arc::clone(&shared), cancel));
        Self {
            inner: Some(shared),
        }
    }

    /// 记录一条连接日志；不阻塞转发路径
    pub fn record(&self, entry: ConnLogEntry) {
        let Some(shared) = self.inner.as_ref() else {
            return;
        };
        let class = class_of(&entry);
        let channel = &shared.channels[class.index()];
        let (dropped, notify) = {
            let mut state = channel.lock();
            if state.closed {
                drop(state);
                crate::metrics::connlog_dropped_inc(class, ConnLogDropReason::WriterClosed);
                return;
            }
            // 头丢：满时淘汰最旧，保留事故最近现场
            let dropped = if state.queue.len() >= channel.cap {
                state.queue.pop_front()
            } else {
                None
            };
            state.queue.push_back(entry);
            let len = state.queue.len();
            (dropped, len == channel.threshold)
        };
        if let Some(entry) = dropped {
            crate::metrics::connlog_dropped_inc(class, ConnLogDropReason::QueueFull);
            warn_queue_full(class);
            drop(entry);
        }
        if notify {
            shared.notify.notify_one();
        }
    }
}

/// 类别由条目派生：`stage=denied → denied`；`error` 非空 → `failed`；否则 `ok`
fn class_of(entry: &ConnLogEntry) -> ConnLogClass {
    if entry.stage == STAGE_DENIED {
        ConnLogClass::Denied
    } else if entry.error.is_some() {
        ConnLogClass::Failed
    } else {
        ConnLogClass::Ok
    }
}

fn warn_rate_limited(slot: &AtomicI64, now: i64, emit: impl FnOnce()) {
    let last = slot.load(Ordering::Relaxed);
    if now - last < WARN_INTERVAL_MS {
        return;
    }
    if slot
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        emit();
    }
}

fn warn_queue_full(class: ConnLogClass) {
    warn_rate_limited(&LAST_QUEUE_FULL_WARN_MS[class.index()], now_ms(), || {
        let dropped_total = crate::metrics::connlog_dropped_total();
        tracing::warn!(
            class = class.as_str(),
            dropped_total,
            interval_secs = WARN_INTERVAL_MS / 1000,
            "连接日志队列已满，已丢弃最旧记录（累计值见 frl_connlog_dropped_total）"
        );
    });
}

fn warn_write_failed(class: ConnLogClass, count: usize, err: &anyhow::Error) {
    warn_rate_limited(&LAST_WRITE_FAILED_WARN_MS[class.index()], now_ms(), || {
        let dropped_total = crate::metrics::connlog_dropped_total();
        tracing::warn!(
            class = class.as_str(),
            count,
            dropped_total,
            error = %err,
            "写入连接日志失败，本批已丢弃并计入 frl_connlog_dropped_total"
        );
    });
}

async fn writer_loop(store: Store, shared: Arc<Shared>, cancel: CancellationToken) {
    /// 任务退出（含 panic）兜底置 closed，避免后续记录被误报为 queue_full
    struct CloseGuard(Arc<Shared>);
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            self.0.close_all();
        }
    }
    let _guard = CloseGuard(Arc::clone(&shared));

    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let over = shared.has_over_threshold();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // 先封口再整队取空：此后到达的记录计 writer_closed，不再入队
                shared.close_all();
                shutdown_flush(&store, &shared).await;
                break;
            }
            _ = ticker.tick() => {
                flush_remaining(&store, &shared).await;
            }
            _ = shared.notify.notified() => {
                // 回到循环顶部按阈值判断是否立即排空
            }
            _ = std::future::ready(()), if over => {
                drain_over_threshold_once(&store, &shared).await;
            }
        }
    }
    tracing::debug!("连接日志刷盘任务已退出");
}

/// 对达到阈值的通道各取一批并写库（每通道单独一句 INSERT）
async fn drain_over_threshold_once(store: &Store, shared: &Shared) {
    for channel in &shared.channels {
        let batch = channel.take_up_to(BATCH_MAX, channel.threshold);
        if !batch.is_empty() {
            write_batch(store, batch).await;
        }
    }
}

/// 500ms 节拍：把各通道不足批量的余量各写一批
async fn flush_remaining(store: &Store, shared: &Shared) {
    for channel in &shared.channels {
        let batch = channel.take_batch(BATCH_MAX);
        if !batch.is_empty() {
            write_batch(store, batch).await;
        }
    }
}

/// 关停刷盘：按通道分块（每块 ≤200 条）；任一块失败后余量逐条计 `write_failed` 并停止重试
async fn shutdown_flush(store: &Store, shared: &Shared) {
    let mut aborted = false;
    for channel in &shared.channels {
        loop {
            let batch = channel.take_batch(BATCH_MAX);
            if batch.is_empty() {
                break;
            }
            if aborted {
                count_write_failed(&batch);
                continue;
            }
            if !write_batch(store, batch).await {
                aborted = true;
            }
        }
    }
    if aborted {
        tracing::warn!("关停刷盘失败，剩余连接日志已按 write_failed 计数并放弃");
    }
}

/// 写一批（≤200 条）；失败时逐条按类别计 `write_failed` 并丢弃本批
async fn write_batch(store: &Store, batch: Vec<ConnLogEntry>) -> bool {
    if batch.is_empty() {
        return true;
    }
    match store.insert_connection_logs(&batch).await {
        Ok(()) => true,
        Err(err) => {
            count_write_failed(&batch);
            let class = class_of(&batch[0]);
            warn_write_failed(class, batch.len(), &err);
            false
        }
    }
}

fn count_write_failed(entries: &[ConnLogEntry]) {
    for entry in entries {
        crate::metrics::connlog_dropped_inc(class_of(entry), ConnLogDropReason::WriteFailed);
    }
}

/// 清理（时间保留期 + 行数上限 + 审计 + 快照），与刷盘解耦；返回是否有行被删除
///
/// checkpoint 由调用方统一执行。保留期读取失败或 `<= 0` 时整体跳过（含审计与快照），
/// 保持原有语义。
pub(crate) async fn prune_expired(store: &Store) -> bool {
    let mut pruned = false;
    // 命令记录固定保留 30 天：独立于连接日志保留期（后者为 0 时也要清）
    let commands_before = now_ms() - COMMAND_RETENTION_DAYS * 86_400 * 1000;
    match store.prune_commands(commands_before).await {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(removed, days = COMMAND_RETENTION_DAYS, "已清理过期命令记录");
        }
        Err(err) => tracing::warn!(error = %err, "清理命令记录失败"),
    }
    let days = match store
        .setting_i64(keys::LOG_RETENTION_DAYS, DEFAULT_RETENTION_DAYS)
        .await
    {
        Ok(days) => days,
        Err(err) => {
            tracing::debug!(error = %err, "读取日志保留期失败，跳过清理");
            return pruned;
        }
    };
    if days <= 0 {
        return pruned;
    }
    let before = now_ms() - days * 86_400 * 1000;
    match store.prune_connection_logs(before).await {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(removed, days, "已清理过期的连接日志");
        }
        Err(err) => tracing::warn!(error = %err, "清理连接日志失败"),
    }

    // 行数上限：天数管不住体积，高频部署需要在时间之外再加一道硬边界
    let max_rows = match store
        .setting_i64(keys::LOG_MAX_ROWS, DEFAULT_MAX_ROWS)
        .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(error = %err, "读取连接日志行数上限失败，跳过削顶");
            DEFAULT_MAX_ROWS
        }
    };
    if max_rows > 0 {
        match store.trim_connection_logs(max_rows).await {
            Ok(0) => {}
            Ok(removed) => {
                pruned = true;
                tracing::info!(removed, max_rows, "连接日志超过行数上限，已按最旧优先削顶");
            }
            Err(err) => tracing::warn!(error = %err, "连接日志行数削顶失败"),
        }
    }

    // 审计单独按固定保留期清理，不受 `log_retention_days` 影响
    let audit_before = now_ms() - AUDIT_RETENTION_DAYS * 86_400 * 1000;
    match store.prune_audit(audit_before).await {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(removed, days = AUDIT_RETENTION_DAYS, "已清理过期审计");
        }
        Err(err) => tracing::warn!(error = %err, "清理审计失败"),
    }

    // 配置快照：按「天数」和「份数」双限清理。份数必须留够，
    // 否则「改错三次就想退回去」会发现第一条已经被清掉了。
    let snapshots_before = now_ms() - crate::store::SNAPSHOT_RETENTION_DAYS * 86_400 * 1000;
    match store
        .prune_config_snapshots(crate::store::SNAPSHOT_KEEP, snapshots_before)
        .await
    {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(
                removed,
                keep = crate::store::SNAPSHOT_KEEP,
                days = crate::store::SNAPSHOT_RETENTION_DAYS,
                "已清理过期配置快照"
            );
        }
        Err(err) => tracing::warn!(error = %err, "清理配置快照失败"),
    }

    pruned
}

#[cfg(test)]
impl ConnLogger {
    /// 单测用空句柄：静默丢弃，不进入队列、不污染全局指标
    pub(crate) fn for_test() -> Self {
        Self { inner: None }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::metrics::{connlog_dropped_snapshot, test_lock};
    use crate::store::STAGE_CONN;

    fn entry(port: u16, stage: &'static str, error: Option<&str>) -> ConnLogEntry {
        ConnLogEntry {
            tunnel_id: 1,
            client_id: 1,
            remote: format!("127.0.0.1:{port}").parse().unwrap(),
            started_at: 1,
            ended_at: 2,
            bytes_in: 0,
            bytes_out: 0,
            error: error.map(str::to_string),
            stage,
        }
    }

    async fn temp_store() -> (Store, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("frl-connlog-test-{}-{}", std::process::id(), seq));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    /// 仅入队的句柄（不启动写任务）：用于验证队列、头丢与分类
    fn unscheduled(caps: [usize; 3]) -> ConnLogger {
        ConnLogger {
            inner: Some(Arc::new(Shared::new(caps))),
        }
    }

    fn cell(snapshot: &[[u64; 3]; 3], class: ConnLogClass, reason: ConnLogDropReason) -> u64 {
        snapshot[class.index()][reason.index()]
    }

    fn queue_ports(logger: &ConnLogger, class: ConnLogClass) -> Vec<u16> {
        let shared = logger.inner.as_ref().expect("非 for_test 句柄");
        shared.channels[class.index()]
            .lock()
            .queue
            .iter()
            .map(|entry| entry.remote.port())
            .collect()
    }

    async fn wait_until(label: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "等待超时：{label}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// 分类入队互不串道，且正常入队不产生任何丢弃计数
    #[tokio::test]
    async fn classification_routes_to_three_channels() {
        let logger = unscheduled([4, 4, 4]);
        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        logger.record(entry(1, STAGE_DENIED, Some("denied")));
        logger.record(entry(2, STAGE_CONN, Some("failed")));
        logger.record(entry(3, STAGE_CONN, None));
        assert_eq!(queue_ports(&logger, ConnLogClass::Denied), vec![1]);
        assert_eq!(queue_ports(&logger, ConnLogClass::Failed), vec![2]);
        assert_eq!(queue_ports(&logger, ConnLogClass::Ok), vec![3]);
        assert_eq!(connlog_dropped_snapshot(), before, "入队成功不计数");
    }

    /// 头丢保留最新、淘汰最旧，并按通道类别计 queue_full
    #[tokio::test]
    async fn queue_full_drops_oldest_and_counts_by_class() {
        let logger = unscheduled([1, 1, 2]);
        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        logger.record(entry(1, STAGE_CONN, None));
        logger.record(entry(2, STAGE_CONN, None));
        logger.record(entry(3, STAGE_CONN, None));
        assert_eq!(
            queue_ports(&logger, ConnLogClass::Ok),
            vec![2, 3],
            "满队应淘汰最旧、保留最新"
        );
        let after = connlog_dropped_snapshot();
        assert_eq!(
            cell(&after, ConnLogClass::Ok, ConnLogDropReason::QueueFull)
                - cell(&before, ConnLogClass::Ok, ConnLogDropReason::QueueFull),
            1
        );
        assert_eq!(
            crate::metrics::connlog_dropped_total(),
            after.iter().flatten().sum::<u64>(),
            "总量必须等于 9 格快照之和"
        );
    }

    /// 某一类洪水不挤占另外两类
    #[tokio::test]
    async fn flood_in_one_channel_does_not_evict_others() {
        let logger = unscheduled([2, 2, 4]);
        let _guard = test_lock().lock().await;
        logger.record(entry(10, STAGE_DENIED, Some("d1")));
        logger.record(entry(11, STAGE_DENIED, Some("d2")));
        logger.record(entry(20, STAGE_CONN, Some("f1")));
        logger.record(entry(21, STAGE_CONN, Some("f2")));
        let before = connlog_dropped_snapshot();
        for port in 30..44 {
            logger.record(entry(port, STAGE_CONN, None));
        }
        assert_eq!(queue_ports(&logger, ConnLogClass::Denied), vec![10, 11]);
        assert_eq!(queue_ports(&logger, ConnLogClass::Failed), vec![20, 21]);
        assert_eq!(queue_ports(&logger, ConnLogClass::Ok), vec![40, 41, 42, 43]);
        let after = connlog_dropped_snapshot();
        assert_eq!(
            cell(&after, ConnLogClass::Ok, ConnLogDropReason::QueueFull)
                - cell(&before, ConnLogClass::Ok, ConnLogDropReason::QueueFull),
            10
        );
        assert_eq!(
            cell(&after, ConnLogClass::Denied, ConnLogDropReason::QueueFull),
            cell(&before, ConnLogClass::Denied, ConnLogDropReason::QueueFull)
        );
        assert_eq!(
            cell(&after, ConnLogClass::Failed, ConnLogDropReason::QueueFull),
            cell(&before, ConnLogClass::Failed, ConnLogDropReason::QueueFull)
        );
    }

    /// `for_test()` 静默丢弃，不进入队列、不污染全局指标
    #[tokio::test]
    async fn for_test_discards_without_touching_metrics() {
        let logger = ConnLogger::for_test();
        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        logger.record(entry(1, STAGE_CONN, None));
        logger.record(entry(2, STAGE_DENIED, Some("d")));
        assert_eq!(connlog_dropped_snapshot(), before);
    }

    /// 关停先封口：队列内已入队条目全部落盘；关停后到达的记录计 writer_closed
    #[tokio::test]
    async fn shutdown_flushes_queued_entries_then_counts_writer_closed() {
        let (store, dir) = temp_store().await;
        let shared = Arc::new(Shared::new([4, 4, 4]));
        let logger = ConnLogger {
            inner: Some(Arc::clone(&shared)),
        };
        for port in 1..=3 {
            logger.record(entry(port, STAGE_CONN, None));
        }
        let cancel = CancellationToken::new();
        cancel.cancel();
        let handle = tokio::spawn(writer_loop(store.clone(), Arc::clone(&shared), cancel));
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("写任务应及时退出")
            .expect("写任务不 panic");
        assert_eq!(store.connection_log_count().await.unwrap(), 3);

        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        logger.record(entry(4, STAGE_CONN, None));
        let after = connlog_dropped_snapshot();
        assert_eq!(
            cell(&after, ConnLogClass::Ok, ConnLogDropReason::WriterClosed)
                - cell(&before, ConnLogClass::Ok, ConnLogDropReason::WriterClosed),
            1
        );
        assert!(
            shared.channels[ConnLogClass::Ok.index()]
                .lock()
                .queue
                .is_empty(),
            "关停后不得再入队"
        );
        drop(_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 退出刷盘分块：>3,640 行必须全部落盘（旧实现整队单条 INSERT 超变量上限必败）
    #[tokio::test]
    async fn shutdown_chunks_more_than_sqlite_variable_limit() {
        let (store, dir) = temp_store().await;
        let shared = Arc::new(Shared::new([1, 1, 4000]));
        let logger = ConnLogger {
            inner: Some(Arc::clone(&shared)),
        };
        for port in 0..3700u16 {
            logger.record(entry(port, STAGE_CONN, None));
        }
        let cancel = CancellationToken::new();
        cancel.cancel();

        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        let handle = tokio::spawn(writer_loop(store.clone(), Arc::clone(&shared), cancel));
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("写任务应及时退出")
            .expect("写任务不 panic");
        assert_eq!(store.connection_log_count().await.unwrap(), 3700);
        assert_eq!(connlog_dropped_snapshot(), before, "全部落盘不应计丢弃");
        drop(_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 正常刷盘失败：整批按类别计 write_failed，申请总量守恒
    #[tokio::test]
    async fn write_failure_counts_write_failed_per_class() {
        let (store, dir) = temp_store().await;
        store
            .exec_for_test("DROP TABLE connection_logs")
            .await
            .unwrap();
        let shared = Arc::new(Shared::new([8, 8, 8]));
        let logger = ConnLogger {
            inner: Some(Arc::clone(&shared)),
        };
        let cancel = CancellationToken::new();
        let handle = tokio::spawn(writer_loop(
            store.clone(),
            Arc::clone(&shared),
            cancel.clone(),
        ));

        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        for port in 0..8u16 {
            logger.record(entry(port, STAGE_CONN, None));
        }
        wait_until("ok 通道 write_failed 计数到 8", || {
            cell(
                &connlog_dropped_snapshot(),
                ConnLogClass::Ok,
                ConnLogDropReason::WriteFailed,
            ) - cell(&before, ConnLogClass::Ok, ConnLogDropReason::WriteFailed)
                == 8
        })
        .await;
        for port in 100..108u16 {
            logger.record(entry(port, STAGE_CONN, Some("boom")));
        }
        wait_until("failed 通道 write_failed 计数到 8", || {
            cell(
                &connlog_dropped_snapshot(),
                ConnLogClass::Failed,
                ConnLogDropReason::WriteFailed,
            ) - cell(
                &before,
                ConnLogClass::Failed,
                ConnLogDropReason::WriteFailed,
            ) == 8
        })
        .await;
        let after = connlog_dropped_snapshot();
        assert_eq!(
            cell(&after, ConnLogClass::Ok, ConnLogDropReason::QueueFull),
            cell(&before, ConnLogClass::Ok, ConnLogDropReason::QueueFull)
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("写任务应及时退出")
            .expect("写任务不 panic");
        drop(_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 退出时首块失败：该块与其余未写条目都按类别计 write_failed，不逐块重试
    #[tokio::test]
    async fn shutdown_first_chunk_failure_counts_remaining_and_stops() {
        let (store, dir) = temp_store().await;
        store
            .exec_for_test("DROP TABLE connection_logs")
            .await
            .unwrap();
        let shared = Arc::new(Shared::new([4, 4, 8]));
        let logger = ConnLogger {
            inner: Some(Arc::clone(&shared)),
        };
        logger.record(entry(1, STAGE_DENIED, Some("d1")));
        logger.record(entry(2, STAGE_DENIED, Some("d2")));
        logger.record(entry(3, STAGE_CONN, Some("f1")));
        logger.record(entry(4, STAGE_CONN, Some("f2")));
        for port in 10..15u16 {
            logger.record(entry(port, STAGE_CONN, None));
        }
        let cancel = CancellationToken::new();
        cancel.cancel();

        let _guard = test_lock().lock().await;
        let before = connlog_dropped_snapshot();
        let handle = tokio::spawn(writer_loop(store.clone(), Arc::clone(&shared), cancel));
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("写任务应及时退出")
            .expect("写任务不 panic");
        let after = connlog_dropped_snapshot();
        let delta = |class| {
            cell(&after, class, ConnLogDropReason::WriteFailed)
                - cell(&before, class, ConnLogDropReason::WriteFailed)
        };
        assert_eq!(delta(ConnLogClass::Denied), 2);
        assert_eq!(delta(ConnLogClass::Failed), 2);
        assert_eq!(delta(ConnLogClass::Ok), 5);
        drop(_guard);
        let _ = std::fs::remove_dir_all(dir);
    }
}
