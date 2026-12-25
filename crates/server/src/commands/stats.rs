//! `frl stats`：流量聚合数据维护。
//!
//! 分钟 / 小时 / 天三档均由后台维护任务按保留期自动清理；这里保留管理员立刻清日层
//! （并留审计）的手动入口。

use anyhow::{Result, bail};

use crate::cli::StatsAction;
use crate::store::{AuditEntry, Store, now_ms};

const MAX_KEEP_DAYS: i64 = 36_500;

pub(crate) async fn stats_command(store: &Store, action: StatsAction) -> Result<()> {
    match action {
        StatsAction::Purge { keep_days } => {
            if !(0..=MAX_KEEP_DAYS).contains(&keep_days) {
                bail!("keep_days 必须在 0..={MAX_KEEP_DAYS}（0 表示删除全部日层数据）");
            }
            let before = now_ms() / 1000 - keep_days * 86_400;
            let removed = store.purge_traffic_day(before).await?;
            store
                .insert_audit(&AuditEntry {
                    at: now_ms(),
                    actor: "cli".to_string(),
                    action: "stats.purge".to_string(),
                    target: Some("traffic_day".to_string()),
                    detail: Some(format!("keep_days={keep_days}，删除 {removed} 行")),
                    ip: None,
                })
                .await?;
            println!("已删除 {removed} 行日层聚合（保留最近 {keep_days} 天）");
            Ok(())
        }
    }
}
