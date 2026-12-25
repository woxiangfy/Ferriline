//! 页面 Schema 注册表：`key` → 生成函数。
//!
//! 新增一页在 `routes::PAGES` 登记并在 [`schema`] 加一行分支；登录页独立走
//! [`login::schema`]（不在菜单里，也不经过会话鉴权）。

pub mod api_tokens;
pub mod audit;
pub mod clients;
pub mod endpoints;
pub mod login;
pub mod logs;
pub mod overview;
pub mod security;
pub mod settings;
pub mod snapshots;
pub mod traffic;
pub mod tunnel_schedules;
pub mod tunnels;

use serde_json::Value;

use super::ctx::UiCtx;

/// 菜单里的全部页面 key（从路由表投影，**不写第二份清单**）
///
/// 只给测试用：生产路径按 key 直接分发，不需要遍历。
///
/// 测试用它做两件事：断言每页都能生成 Schema（新增页面漏注册会当场红），
/// 以及断言 testId 不重复。
#[cfg(test)]
pub fn registered() -> Vec<&'static str> {
    super::routes::PAGES.iter().map(|meta| meta.key).collect()
}

/// 按 key 生成页面 Schema；未知 key 返回 `None`（→ 404）
pub fn schema(ctx: &UiCtx, key: &str) -> Option<Value> {
    let mut schema = match key {
        "overview" => Some(overview::schema(ctx)),
        "traffic" => Some(traffic::schema(ctx)),
        "clients" => Some(clients::schema(ctx)),
        "tunnels" => Some(tunnels::schema(ctx)),
        "endpoints" => Some(endpoints::schema(ctx)),
        "logs" => Some(logs::schema(ctx)),
        "audit" => Some(audit::schema(ctx)),
        "snapshots" => Some(snapshots::schema(ctx)),
        "api_tokens" => Some(api_tokens::schema(ctx)),
        "settings" => Some(settings::schema(ctx)),
        "security" => Some(security::schema(ctx)),
        _ => None,
    }?;
    // 表单说明统一常显（内核默认只在聚焦时显示），在出口做一次
    super::parts::show_hints(&mut schema);
    Some(schema)
}
