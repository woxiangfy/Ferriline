//! `frl schedule`：隧道定时开关规则（17 册 §7）。
//!
//! 校验与写入只有 store 一份（cron 归一化、永不触发拒绝、重复 409、单隧道上限）：
//! CLI 只做参数拼装、审计归属 `cli` 与结果打印。运行中的服务端按 30s 兜底轮询从库里
//! 看到 CLI 的改动；要立刻生效请走管理面。

use anyhow::{Result, bail};
use chrono::{Local, TimeZone};

use crate::cli::ScheduleAction;
use crate::store::{
    AuditEntry, ScheduleAction as RuleAction, SchedulePatch, ScheduleRow, ScheduleSpec, Store,
    now_ms,
};

/// 全局暂停开关的设置项键（与 `schedule::PAUSE_SETTING_KEY` 同一字符串）
const PAUSE_KEY: &str = "tunnel_schedule_enabled";

pub(crate) async fn schedule_command(store: &Store, action: ScheduleAction) -> Result<()> {
    match action {
        ScheduleAction::List { tunnel } => list(store, tunnel.as_deref()).await,
        ScheduleAction::Add {
            tunnel,
            cron,
            action,
            note,
            disabled,
        } => add(store, &tunnel, &cron, &action, &note, !disabled).await,
        ScheduleAction::Set {
            id,
            cron,
            action,
            note,
            enable,
            disable,
        } => set(store, id, cron, action, note, enable, disable).await,
        ScheduleAction::Rm { id } => rm(store, id).await,
        ScheduleAction::Run { id } => run(store, id).await,
        ScheduleAction::Pause => set_paused(store, false).await,
        ScheduleAction::Resume => set_paused(store, true).await,
    }
}

/// 解析 `--tunnel <client>/<name>` 为隧道 id
async fn resolve_tunnel(store: &Store, spec: &str) -> Result<i64> {
    let Some((client_name, tunnel_name)) = spec.split_once('/') else {
        bail!("--tunnel 格式应为 <client>/<name>，收到 {spec:?}");
    };
    let Some(client) = store.client_by_name(client_name).await? else {
        bail!("客户端不存在: {client_name}");
    };
    let Some(tunnel) = store
        .tunnels_for_client(client.id)
        .await?
        .into_iter()
        .find(|tunnel| tunnel.name == tunnel_name)
    else {
        bail!("隧道不存在: {spec}");
    };
    Ok(tunnel.id)
}

async fn tunnel_labels(store: &Store) -> Result<std::collections::HashMap<i64, String>> {
    let clients: std::collections::HashMap<i64, String> = store
        .clients()
        .await?
        .into_iter()
        .map(|client| (client.id, client.name))
        .collect();
    let labels = store
        .tunnels()
        .await?
        .into_iter()
        .map(|tunnel| {
            let client = clients
                .get(&tunnel.client_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", tunnel.client_id));
            (tunnel.id, format!("{client}/{}", tunnel.name))
        })
        .collect();
    Ok(labels)
}

fn next_text(row: &ScheduleRow) -> String {
    match (row.is_enabled(), row.next_run_at) {
        (false, _) => "（已停用）".to_string(),
        (true, Some(ms)) => format_local_ms(ms),
        (true, None) => "-".to_string(),
    }
}

/// 下次执行按服务器本地时区展示（与 cron 的解释口径一致）
fn format_local_ms(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{ms}ms"),
    }
}

fn last_text(row: &ScheduleRow) -> String {
    match row.last_result.as_deref() {
        None => "-".to_string(),
        Some(result) => match row.last_error.as_deref() {
            Some(error) if !error.is_empty() => format!("{result}（{error}）"),
            _ => result.to_string(),
        },
    }
}

async fn list(store: &Store, tunnel: Option<&str>) -> Result<()> {
    let rows = match tunnel {
        Some(spec) => {
            let tunnel_id = resolve_tunnel(store, spec).await?;
            store.schedules_for_tunnel(tunnel_id).await?
        }
        None => store.schedules().await?,
    };
    if rows.is_empty() {
        println!("暂无定时规则");
        return Ok(());
    }
    let labels = tunnel_labels(store).await?;
    println!(
        "{:<4} {:<26} {:<7} {:<20} {:<20} {:<10} {:<4} 备注",
        "ID", "隧道", "动作", "cron", "下次执行", "上次结果", "启用"
    );
    for row in &rows {
        println!(
            "{:<4} {:<26} {:<7} {:<20} {:<20} {:<10} {:<4} {}",
            row.id,
            labels
                .get(&row.tunnel_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", row.tunnel_id)),
            row.action,
            row.cron,
            next_text(row),
            last_text(row),
            if row.is_enabled() { "是" } else { "否" },
            if row.note.is_empty() { "-" } else { &row.note }
        );
    }
    Ok(())
}

async fn add(
    store: &Store,
    tunnel: &str,
    cron: &str,
    action: &str,
    note: &str,
    enabled: bool,
) -> Result<()> {
    let tunnel_id = resolve_tunnel(store, tunnel).await?;
    let row = store
        .add_schedule(
            ScheduleSpec {
                tunnel_id,
                action,
                cron,
                enabled,
                note,
            },
            "cli",
        )
        .await?;
    println!(
        "已新增定时规则 #{}：{tunnel} {} {:?}，{}",
        row.id,
        row.action,
        row.cron,
        if row.is_enabled() {
            format!("下次执行 {}", next_text(&row))
        } else {
            "已停用（不排期）".to_string()
        }
    );
    println!("运行中的服务端最迟 30s 生效；急用请走管理面");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn set(
    store: &Store,
    id: i64,
    cron: Option<String>,
    action: Option<String>,
    note: Option<String>,
    enable: bool,
    disable: bool,
) -> Result<()> {
    if cron.is_none() && action.is_none() && note.is_none() && !enable && !disable {
        bail!("没有指定要修改的字段（--cron / --action / --note / --enable / --disable）");
    }
    let patch = SchedulePatch {
        action: action.as_deref(),
        cron: cron.as_deref(),
        enabled: if enable {
            Some(true)
        } else if disable {
            Some(false)
        } else {
            None
        },
        note: note.as_deref(),
    };
    let Some(row) = store.patch_schedule(id, patch, "cli").await? else {
        bail!("规则不存在: {id}");
    };
    println!(
        "已更新定时规则 #{}：{} {}，{}",
        row.id,
        row.action,
        row.cron,
        if row.is_enabled() {
            format!("下次执行 {}", next_text(&row))
        } else {
            "已停用（不排期）".to_string()
        }
    );
    Ok(())
}

async fn rm(store: &Store, id: i64) -> Result<()> {
    if !store.delete_schedule(id, "cli").await? {
        bail!("规则不存在: {id}");
    }
    println!("已删除定时规则 #{id}（不影响隧道当前状态）");
    Ok(())
}

/// 立即执行一次：应用动作，但不推进 `next_run_at`、不改 `last_*`（同 REST `/run`）
async fn run(store: &Store, id: i64) -> Result<()> {
    let Some(rule) = store.schedule_by_id(id).await? else {
        bail!("规则不存在: {id}");
    };
    let action = RuleAction::parse(&rule.action)?;
    let Some(enabled) = store
        .set_tunnel_enabled_by_id(rule.tunnel_id, action)
        .await?
    else {
        bail!("规则所属隧道不存在: {}", rule.tunnel_id);
    };
    store
        .insert_audit(&AuditEntry {
            at: now_ms(),
            actor: "cli".to_string(),
            action: "schedule.run".to_string(),
            target: Some(format!("schedule:{id}")),
            detail: Some(format!(
                "tunnel={} action={} enabled={}",
                rule.tunnel_id, rule.action, enabled as i64
            )),
            ip: None,
        })
        .await?;
    println!(
        "已执行定时规则 #{id}：action={}，隧道 #{} 现为{}（运行中的服务端 15s 内重收敛）",
        rule.action,
        rule.tunnel_id,
        if enabled { "启用" } else { "禁用" }
    );
    Ok(())
}

async fn set_paused(store: &Store, running: bool) -> Result<()> {
    let value = if running { "1" } else { "0" };
    store.set_setting(PAUSE_KEY, value).await?;
    if running {
        println!("已恢复全局定时（tunnel_schedule_enabled = 1）；运行中的服务端最迟 30s 生效");
    } else {
        println!(
            "已暂停全局定时（tunnel_schedule_enabled = 0）；运行中的服务端最迟 30s 生效，\
             到期规则不执行、恢复后不补"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例独立临时目录（结束后尽量清理；Windows 下连接池释放可能有延迟，忽略清理失败）
    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-schedule-cli-{}-{}-{}",
            std::process::id(),
            seq,
            nanos
        ));
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    async fn temp_tunnel(store: &Store) -> (String, String) {
        let (client, _) = store
            .add_client("cli-host", None, None, None)
            .await
            .unwrap();
        store
            .add_tunnel(client, "ssh", "tcp", 33_101, "127.0.0.1", 22)
            .await
            .unwrap();
        ("cli-host".to_string(), "ssh".to_string())
    }

    /// `--tunnel client/name` 解析：缺 `/`、客户端不存在、隧道不存在都要报错
    #[tokio::test]
    async fn resolve_tunnel_rejects_bad_specs() {
        let (store, dir) = temp_store().await;
        let (client, name) = temp_tunnel(&store).await;
        assert!(resolve_tunnel(&store, "no-slash").await.is_err());
        assert!(resolve_tunnel(&store, "ghost/ssh").await.is_err());
        assert!(resolve_tunnel(&store, "cli-host/ghost").await.is_err());
        let id = resolve_tunnel(&store, &format!("{client}/{name}"))
            .await
            .unwrap();
        assert!(id > 0);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 新增 / 修改 / 删除走同一份 store 校验，审计 actor 必须是 `cli`
    #[tokio::test]
    async fn add_set_rm_audit_as_cli() {
        let (store, dir) = temp_store().await;
        let (client, name) = temp_tunnel(&store).await;
        let spec = format!("{client}/{name}");

        add(&store, &spec, "0 8 * * *", "on", "早班", true)
            .await
            .unwrap();
        let rows = store.schedules().await.unwrap();
        assert_eq!(rows.len(), 1);
        let id = rows[0].id;
        assert_eq!(rows[0].note, "早班");
        assert!(rows[0].next_run_at.is_some());

        // 同样的 (cron, action) 重复新增必须被 store 拒绝（409 冲突语义）
        assert!(
            add(&store, &spec, "0 8 * * *", "on", "", true)
                .await
                .is_err()
        );

        set(&store, id, None, None, Some("改名".into()), false, true)
            .await
            .unwrap();
        let row = store.schedule_by_id(id).await.unwrap().unwrap();
        assert!(!row.is_enabled());
        assert!(row.next_run_at.is_none());
        assert_eq!(row.note, "改名");

        // 没有任何修改字段要报错，不静默成功
        assert!(
            set(&store, id, None, None, None, false, false)
                .await
                .is_err()
        );

        rm(&store, id).await.unwrap();
        assert!(store.schedules().await.unwrap().is_empty());
        assert!(rm(&store, id).await.is_err());

        let audit = store.recent_audit(10).await.unwrap();
        let actions: Vec<&str> = audit.iter().map(|row| row.action.as_str()).collect();
        assert!(actions.contains(&"schedule.create"));
        assert!(actions.contains(&"schedule.update"));
        assert!(actions.contains(&"schedule.delete"));
        assert!(audit.iter().all(|row| row.actor == "cli"));
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `run` 立即应用动作但不推进 next_run_at / 不改 last_*，并写 `schedule.run` 审计
    #[tokio::test]
    async fn run_applies_action_without_advancing_schedule() {
        let (store, dir) = temp_store().await;
        let (client, name) = temp_tunnel(&store).await;
        let spec = format!("{client}/{name}");
        add(&store, &spec, "0 8 * * *", "off", "", true)
            .await
            .unwrap();
        let before = store.schedules().await.unwrap().remove(0);
        let tunnel_id = before.tunnel_id;

        // 打开隧道，再执行 off 规则
        store
            .set_tunnel_enabled_by_id(tunnel_id, RuleAction::On)
            .await
            .unwrap();
        run(&store, before.id).await.unwrap();
        let tunnel = store.tunnel_by_id(tunnel_id).await.unwrap().unwrap();
        assert_eq!(tunnel.enabled, 0);

        let after = store.schedule_by_id(before.id).await.unwrap().unwrap();
        assert_eq!(after.next_run_at, before.next_run_at);
        assert_eq!(after.last_run_at, None);
        assert_eq!(after.last_result, None);

        let audit = store.recent_audit(10).await.unwrap();
        assert!(
            audit
                .iter()
                .any(|row| row.action == "schedule.run" && row.actor == "cli")
        );
        assert!(run(&store, 99_999).await.is_err());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pause / resume 只改全局开关设置项（0/1）
    #[tokio::test]
    async fn pause_and_resume_toggle_global_switch() {
        let (store, dir) = temp_store().await;
        set_paused(&store, false).await.unwrap();
        assert_eq!(
            store.setting(PAUSE_KEY).await.unwrap().as_deref(),
            Some("0")
        );
        set_paused(&store, true).await.unwrap();
        assert_eq!(
            store.setting(PAUSE_KEY).await.unwrap().as_deref(),
            Some("1")
        );
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }
}
