//! 17 册：隧道定时规则（CRUD 校验、到期推进、上限与级联、事务化执行、暂停窗口）。

use super::temp_store;
use crate::store::schedules::MAX_SCHEDULES_PER_TUNNEL;
use crate::store::{FireOutcome, ScheduleAction, SchedulePatch, ScheduleSpec, Store, now_ms};

/// 新建规则的快捷构造（默认启用、无备注）
fn sched_spec<'a>(tunnel_id: i64, action: &'a str, cron: &'a str) -> ScheduleSpec<'a> {
    ScheduleSpec {
        tunnel_id,
        action,
        cron,
        enabled: true,
        note: "",
    }
}

/// 建一个客户端 + 一条 tcp 隧道，返回隧道 id
async fn temp_tunnel(store: &Store) -> i64 {
    let (client, _) = store
        .add_client("sched-host", None, None, None)
        .await
        .unwrap();
    store
        .add_tunnel(client, "ssh", "tcp", 33_001, "127.0.0.1", 22)
        .await
        .unwrap()
}

/// CRUD、归一化与校验边界（非法动作 / 永不触发 / 年字段 / 重复 / 备注）
#[tokio::test]
async fn schedule_crud_and_validation() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "off", "0 18 * * *"), "admin")
        .await
        .unwrap();
    assert_eq!(row.action, "off");
    assert!(
        row.next_run_at.unwrap() > now_ms(),
        "新规则必须有未来的 next_run_at"
    );
    assert_eq!(row.last_result, None, "从未执行");
    assert!(row.is_enabled());

    // 归一化：连续空白压成一个空格，首尾空白去掉
    let normalized = store
        .add_schedule(sched_spec(tunnel, "on", "  0   8 * * *  "), "cli")
        .await
        .unwrap();
    assert_eq!(normalized.cron, "0 8 * * *");

    // 6 段（秒级）合法
    let seconds = store
        .add_schedule(sched_spec(tunnel, "on", "*/10 * * * * *"), "cli")
        .await
        .unwrap();
    assert!(seconds.next_run_at.unwrap() > now_ms());

    // 重复 (cron, action) → 冲突
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 18 * * *"), "admin")
            .await
            .is_err()
    );

    // 非法动作
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "restart", "0 18 * * *"), "admin")
            .await
            .is_err()
    );
    // 永不触发（2 月 30 日）
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 0 30 2 *"), "admin")
            .await
            .is_err()
    );
    // 乱串
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "garbage ***"), "admin")
            .await
            .is_err()
    );
    // 年字段不允许
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 8 * * * 2027"), "admin")
            .await
            .is_err()
    );
    // 隧道不存在
    assert!(
        store
            .add_schedule(sched_spec(999_999, "on", "0 8 * * *"), "admin")
            .await
            .is_err()
    );
    // 备注超长
    let long_note = "记".repeat(201);
    assert!(
        store
            .add_schedule(
                ScheduleSpec {
                    note: &long_note,
                    ..sched_spec(tunnel, "on", "0 9 * * *")
                },
                "admin"
            )
            .await
            .is_err()
    );

    assert_eq!(store.schedules_for_tunnel(tunnel).await.unwrap().len(), 3);
    assert_eq!(store.schedules().await.unwrap().len(), 3);

    // patch：改 cron 重算 next；改停用清 next；改备注不动 next
    let before_next = row.next_run_at.unwrap();
    let repointed = store
        .patch_schedule(
            row.id,
            SchedulePatch {
                cron: Some("*/10 * * * *"),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repointed.cron, "*/10 * * * *");
    assert_ne!(repointed.next_run_at, Some(before_next));

    let disabled = store
        .patch_schedule(
            row.id,
            SchedulePatch {
                enabled: Some(false),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!disabled.is_enabled());
    assert_eq!(disabled.next_run_at, None, "停用的规则不排期");

    // 删除
    assert!(store.delete_schedule(seconds.id, "admin").await.unwrap());
    assert!(store.schedule_by_id(seconds.id).await.unwrap().is_none());
    assert!(store.delete_schedule(seconds.id, "admin").await.is_ok());
    assert!(
        !store.delete_schedule(seconds.id, "admin").await.unwrap(),
        "二次删除返回 false"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 到期推进（CAS）、错过不补（skip_overdue）与原子动作（on/off/toggle）
#[tokio::test]
async fn schedule_due_skip_and_actions() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "toggle", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 人工把运行态推到「已到期」（模拟停机期间错过）
    let past = now_ms() - 60_000;
    assert!(
        store
            .advance_schedule(row.id, row.next_run_at.unwrap(), past, "ok", None)
            .await
            .unwrap()
    );
    // CAS：旧的 expected_next 不再命中
    assert!(
        !store
            .advance_schedule(row.id, row.next_run_at.unwrap(), now_ms(), "ok", None)
            .await
            .unwrap()
    );

    // 到期查询命中
    let due = store.next_due_schedule(now_ms()).await.unwrap().unwrap();
    assert_eq!(due.id, row.id);
    assert!(
        store.ms_until_next(now_ms()).await.unwrap().is_none(),
        "只有一条规则且已到期"
    );

    // skip_overdue：不执行动作（enabled 不变），只把 next_run_at 重算到未来
    assert_eq!(store.skip_overdue(now_ms()).await.unwrap(), 1);
    let after = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(after.next_run_at.unwrap() > now_ms());
    assert_eq!(
        after.last_result.as_deref(),
        Some("ok"),
        "skip 不碰 last_*：之前的运行态保持原样"
    );
    assert!(store.next_due_schedule(now_ms()).await.unwrap().is_none());

    // 原子动作：toggle 翻转、on/off 幂等；隧道不存在 → None
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Toggle)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Toggle)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::On)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::On)
            .await
            .unwrap(),
        Some(true),
        "on 幂等"
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Off)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Off)
            .await
            .unwrap(),
        Some(false),
        "off 幂等"
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(999_999, ScheduleAction::On)
            .await
            .unwrap(),
        None
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 单隧道上限与随隧道级联删除
#[tokio::test]
async fn schedule_limit_and_cascade() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    // 塞满 16 条（cron 各不相同）
    for hour in 0..super::schedules::MAX_SCHEDULES_PER_TUNNEL {
        store
            .add_schedule(
                sched_spec(tunnel, "on", &format!("0 {hour} * * *")),
                "admin",
            )
            .await
            .unwrap();
    }
    // 第 17 条被拒
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "on", "0 23 * * *"), "admin")
            .await
            .is_err()
    );

    // 删除隧道 → 规则级联消失
    assert!(store.delete_tunnel(tunnel).await.unwrap());
    assert!(store.schedules_for_tunnel(tunnel).await.unwrap().is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

/// fire_schedule：事务化执行（CAS 推进 + 原子动作）、未到期跳过、隧道已删防御
#[tokio::test]
async fn schedule_fire_cas_and_actions() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "toggle", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 未到期 → Skipped，且不产生任何运行态
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );
    let untouched = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert_eq!(untouched.last_result, None);
    assert_eq!(untouched.next_run_at, row.next_run_at);

    // 人工推到到期（模拟「调度器看到它已到期」）→ Applied，toggle 翻转
    store
        .advance_schedule(
            row.id,
            row.next_run_at.unwrap(),
            now_ms() - 1_000,
            "ok",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Applied { enabled: false }
    );
    let fired = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(fired.next_run_at.unwrap() > now_ms(), "执行后重算到未来");
    assert_eq!(fired.last_result.as_deref(), Some("ok"));
    assert_eq!(fired.last_run_at, Some(fired.updated_at));

    // 已推进的规则再 fire → Skipped（同一时刻不会重复执行）
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );

    // 隧道删除 → 规则级联消失 → Skipped（防御路径）
    assert!(store.delete_tunnel(tunnel).await.unwrap());
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 暂停窗口的 D3 不变量（store 边界）：暂停期间滚动重算不执行，恢复后没有可补的到期规则
///
/// 调度器 tick 在暂停分支调用 `skip_overdue`（schedule.rs）；这里直接在 store 层验证
/// 该调用序列的端到端效果：到期规则被滚动 → 隧道状态不变 → fire 回 Skipped。
#[tokio::test]
async fn schedule_pause_window_never_fires() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "off", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 暂停窗口内规则到期（人工推到过去，模拟停机 / 暂停期间积累）
    let due = now_ms() - 60_000;
    store
        .advance_schedule(row.id, row.next_run_at.unwrap(), due, "ok", None)
        .await
        .unwrap();

    // 暂停分支：滚动重算，不执行动作
    assert_eq!(store.skip_overdue(now_ms()).await.unwrap(), 1);
    let rolled = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(
        rolled.next_run_at.unwrap() > now_ms(),
        "next_run_at 已滚到未来"
    );
    assert_eq!(
        store.tunnel_by_id(tunnel).await.unwrap().unwrap().enabled,
        1,
        "隧道状态不变"
    );

    // 恢复：库里没有 overdue 规则，fire 只能返回 Skipped（不补执行）
    assert!(store.next_due_schedule(now_ms()).await.unwrap().is_none());
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );
    assert_eq!(
        store.tunnel_by_id(tunnel).await.unwrap().unwrap().enabled,
        1
    );

    let _ = std::fs::remove_dir_all(dir);
}
