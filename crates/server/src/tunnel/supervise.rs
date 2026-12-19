//! 隧道侧长驻任务的崩溃自愈（accept / 收包循环共用）
//!
//! 早先只有 TCP 隧道的 accept 任务有外层监管：任务一旦 panic（数据面里一处
//! `unwrap`、一次越界索引）或未取消却自己退出，端口就再也没有人收连接，而 DB
//! 里的 `state` 仍是 `running`——UI 显示正常、用户连不上。UDP 隧道（收包循环）与
//! 域名分流端口（每端口的 accept 循环）同样必须被监管，否则同一种失效模式会以
//! 「端口静默失联但状态仍是 running」的形式重现。
//!
//! 监管语义（三类任务一致）：
//! - 取消（禁用 / 改端口 / 进程退出）：正常结束，不计数；
//! - panic 或「没被取消却自己退出」：按退避重建监听，并累加 `frl_tunnel_restarts_total`；
//! - 重建时 bind 失败（端口被抢）：按同一退避继续试，只记 `debug`，不算一次重建。

use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// 重建监听的退避：首次 200ms，逐次翻倍，上限 30s
///
/// 端口被别的进程抢走时（改端口后又被人占了），无限快速重试只会烧 CPU 与刷日志；
/// 30s 的重试间隔足够短到「别人释放后很快恢复」，也足够长到不再制造噪声。
const REBIND_BACKOFF_START: Duration = Duration::from_millis(200);
const REBIND_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// 日志归属：隧道任务带 `tunnel_id`，域名端口任务带 `port`
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope {
    Tunnel(i64),
    Port(u16),
}

/// 按 scope 打同一条日志，保留结构化字段名（`tunnel_id` / `port`）
macro_rules! scope_log {
    ($level:ident, $scope:expr, $($field:tt)*) => {
        match $scope {
            Scope::Tunnel(tunnel_id) => tracing::$level!(tunnel_id, $($field)*),
            Scope::Port(port) => tracing::$level!(port, $($field)*),
        }
    };
}

/// 反复执行 `once()`，直到取消为止；返回因异常退出而重建的次数
///
/// `once` 返回 `true` 表示真的跑过一轮 accept / 收包循环，`false` 表示重建时
/// bind 失败（未进入循环，不算一次重建）。
pub(crate) async fn supervise<F, Fut>(
    cancel: &CancellationToken,
    scope: Scope,
    task: &'static str,
    mut once: F,
) -> u64
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    let mut restarts = 0u64;
    let mut backoff = REBIND_BACKOFF_START;
    loop {
        let joined = tokio::spawn(once()).await;
        if cancel.is_cancelled() {
            break;
        }
        match joined {
            Ok(true) => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                scope_log!(
                    warn,
                    scope,
                    task,
                    "{} 在没有取消的情况下退出，正在重建监听",
                    task
                );
            }
            Ok(false) => {}
            Err(err) if err.is_panic() => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                scope_log!(error, scope, task, error = %err, "{} panic，正在重建监听", task);
            }
            Err(err) => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                scope_log!(
                    warn,
                    scope,
                    task,
                    error = %err,
                    "{} 被取消，正在重建监听",
                    task
                );
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(REBIND_BACKOFF_MAX);
    }
    restarts
}

/// 任务随取消退出后，如果曾重建过，补一条汇总 `warn` 便于日志聚合
pub(crate) fn log_summary(scope: Scope, task: &'static str, restarts: u64) {
    if restarts > 0 {
        scope_log!(
            warn,
            scope,
            restarts,
            task,
            "{} 曾被重建（查看上方的 panic / 异常退出日志）",
            task
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：任务 panic 之后必须被重建，而且只算一次重建
    ///
    /// 用「第一次 panic、第二次主动取消」的假任务钉住重建行为。
    #[tokio::test]
    async fn task_is_rebuilt_after_panic() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let cancel = CancellationToken::new();
        let attempts = StdArc::new(AtomicUsize::new(0));
        let before = crate::metrics::tunnel_restart_total();

        let restarts = {
            let attempts = StdArc::clone(&attempts);
            let cancel_for_task = cancel.clone();
            supervise(&cancel, Scope::Tunnel(1), "测试任务", move || {
                let round = attempts.fetch_add(1, AtomicOrdering::Relaxed);
                let cancel = cancel_for_task.clone();
                async move {
                    if round == 0 {
                        panic!("模拟任务崩溃");
                    }
                    cancel.cancel();
                    true
                }
            })
            .await
        };

        assert_eq!(attempts.load(AtomicOrdering::Relaxed), 2, "应重试一次");
        assert_eq!(restarts, 1, "panic 只算一次重建");
        assert!(
            crate::metrics::tunnel_restart_total() > before,
            "重建必须进指标（否则线上看不见端口死过）"
        );
    }

    /// 未取消却自己退出（例如内层循环误用 `break`）同样要重建并计数
    #[tokio::test]
    async fn clean_exit_without_cancel_is_rebuilt() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let cancel = CancellationToken::new();
        let attempts = StdArc::new(AtomicUsize::new(0));
        let before = crate::metrics::tunnel_restart_total();

        let restarts = {
            let attempts = StdArc::clone(&attempts);
            let cancel_for_task = cancel.clone();
            // 域名端口任务走 `Scope::Port`：确认同一套监管对非隧道 scope 生效
            supervise(
                &cancel,
                Scope::Port(8443),
                "域名端口任务",
                move || {
                    let round = attempts.fetch_add(1, AtomicOrdering::Relaxed);
                    let cancel = cancel_for_task.clone();
                    async move {
                        if round >= 1 {
                            cancel.cancel();
                        }
                        true
                    }
                },
            )
            .await
        };

        assert_eq!(attempts.load(AtomicOrdering::Relaxed), 2);
        assert_eq!(restarts, 1, "未取消自行退出算一次重建");
        assert!(crate::metrics::tunnel_restart_total() > before);
    }

    /// 绑定失败（返回 `false`）不消耗重建计数，但要继续重试
    #[tokio::test]
    async fn bind_failure_retries_without_counting_as_restart() {
        let cancel = CancellationToken::new();
        let rounds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let restarts = {
            let rounds = std::sync::Arc::clone(&rounds);
            let cancel_for_task = cancel.clone();
            supervise(&cancel, Scope::Tunnel(2), "测试任务", move || {
                let round = rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let cancel = cancel_for_task.clone();
                async move {
                    if round == 2 {
                        cancel.cancel();
                    }
                    // 前两次都「绑定失败」：没有跑过 accept 循环
                    false
                }
            })
            .await
        };

        assert_eq!(rounds.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(restarts, 0, "bind 失败不算重建");
    }
}
