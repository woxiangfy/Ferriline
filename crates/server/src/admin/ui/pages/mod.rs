//! 页面 Schema 注册表：`key` → 生成函数。
//!
//! 新增一页只在这里加一行，并在 `routes::PAGES` 把 `migrated` 改成 `true`。

pub mod audit;
pub mod clients;
pub mod endpoints;
pub mod logs;
pub mod overview;
pub mod placeholder;
pub mod security;
pub mod settings;
pub mod snapshots;
pub mod tunnel_schedules;
pub mod tunnels;

use serde_json::Value;

use super::ctx::UiCtx;

/// 已迁到 SDUI 的页面 key（从路由表投影，**不写第二份清单**）
///
/// 只给测试用：生产路径按 key 直接分发，不需要遍历。
///
/// 测试用它做两件事：断言每个已迁移页都能生成 Schema（标了 `migrated` 却没分支会当场红），
/// 以及断言 testId 不重复。
#[cfg(test)]
pub fn registered() -> Vec<&'static str> {
    super::routes::PAGES
        .iter()
        .filter(|meta| meta.migrated)
        .map(|meta| meta.key)
        .collect()
}

/// 按 key 生成页面 Schema；未知 key 返回 `None`（→ 404）
pub fn schema(ctx: &UiCtx, key: &str) -> Option<Value> {
    let mut schema = match key {
        // 占位页要带目标页，由 query 决定，单独走 `placeholder::schema`
        "placeholder" => None,
        "overview" => Some(overview::schema(ctx)),
        "clients" => Some(clients::schema(ctx)),
        "tunnels" => Some(tunnels::schema(ctx)),
        "endpoints" => Some(endpoints::schema(ctx)),
        "logs" => Some(logs::schema(ctx)),
        "audit" => Some(audit::schema(ctx)),
        "snapshots" => Some(snapshots::schema(ctx)),
        "settings" => Some(settings::schema(ctx)),
        "security" => Some(security::schema(ctx)),
        _ => None,
    }?;
    // 表单说明统一常显（内核默认只在聚焦时显示），在出口做一次
    super::parts::show_hints(&mut schema);
    Some(schema)
}
