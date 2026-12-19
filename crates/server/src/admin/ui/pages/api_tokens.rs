//! API 令牌页：对外接口（`/<入口前缀>/v1/*`）的 Bearer 凭据与权限。
//!
//! - 列表只显示名称 / scope / 状态 / 到期 / 最近使用，**永不下发明文与哈希**；
//! - 新建走弹窗（事件模式），创建成功后把一次性令牌弹窗叠在上面（与客户端接入码同款），
//!   用 `dismiss_layers(2)` 一次关两层并刷新；
//! - 吊销必须先确认，立即生效；
//! - 本页与 Web 登录会话无关：令牌不能用来登录管理端，管理端 Cookie 也不能调 v1。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    button, chain_button, clip, close, code_block, confirm, dialog, dialog_w, dismiss_layers, mono,
    query_table, refresh_button, row_actions, row_button, status,
};

/// 新建令牌时表单的默认有效期（天）：与后端默认值一致（20 册 D11）
const DEFAULT_EXPIRES_DAYS: i64 = 90;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "id",
            "label": "ID",
            "width": 56,
            "body": mono("${'#' + record.id}")
        },
        {
            "key": "name",
            "label": "名称",
            "width": 160,
            "body": mono("${record.name}")
        },
        {
            "key": "scopes",
            "label": "权限（scope）",
            "body": clip("${record.scopes_text}", 240)
        },
        {
            "key": "status",
            "label": "状态",
            "width": 92,
            "mapping": { "active": "有效", "expired": "已过期", "revoked": "已吊销" },
            "body": status("${record.status}", json!({
                "active": { "text": "有效", "color": "success" },
                "expired": { "text": "已过期", "color": "warning" },
                "revoked": { "text": "已吊销", "color": "error" }
            }))
        },
        {
            "key": "expires_at",
            "label": "到期",
            "width": 120,
            "body": text("${record.expires_at ? ago(record.expires_at) : '长期'}").build()
        },
        {
            "key": "last_used",
            "label": "最近使用",
            "width": 160,
            "body": text("${record.last_used_at ? ago(record.last_used_at) + (record.last_used_ip ? ' · ' + record.last_used_ip : '') : '从未'}").build()
        },
        {
            "key": "created_by",
            "label": "创建者",
            "width": 80,
            "body": mono("${record.created_by}")
        }
    ]);

    // 页面标题由顶栏路由 meta 承担；用法与明文警示已在一屏弹窗（创建/展示令牌）里，
    // 列表页不再放页头警示；工具栏只留刷新与新建，不再放统计摘要
    let body = vec![
        query_table(
            columns,
            Some("还没有 API 令牌"),
            vec![refresh_button(), create_button(ctx)],
        )
        .prop("items", "${items}")
        .prop("rowKey", "id")
        .content("rowActions", [row_actions_cell(ctx)])
        .test_id("api-tokens-table"),
    ];

    Node::new("page")
        .source(ctx.url("/api/api-tokens"))
        .body(body)
        .build()
}

fn create_button(ctx: &UiCtx) -> Node {
    chain_button("新建令牌", json!([create_dialog(ctx)]))
        .prop("prependIcon", "mdi-plus")
        .prop("size", "small")
        .test_id("api-tokens-create")
}

fn create_dialog(ctx: &UiCtx) -> Value {
    dialog_w(
        "新建 API 令牌",
        580,
        json!({}),
        vec![create_form(ctx)],
        vec![],
    )
}

/// 新建表单：事件模式（提交成功后要把一次性令牌交给弹窗展示）
fn create_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        .prop("submitMode", "event")
        .prop("actionsAlign", "end")
        .body([
            Node::new("input-text")
                .prop("name", "name")
                .prop("label", "名称")
                .prop("required", true)
                .prop("maxlength", 64)
                .prop("counter", 64)
                .prop("placeholder", "例如：prometheus-probe"),
            Node::new("select")
                .prop("name", "scopes")
                .prop("label", "权限（scope）")
                .prop("multiple", true)
                .prop("chips", true)
                .prop("closableChips", true)
                .prop("required", true)
                .prop(
                    "rules",
                    json!({
                        "validator": "${value && value.length > 0}",
                        "messages": { "validator": "至少选择一个 scope" },
                    }),
                )
                .prop(
                    "items",
                    json!([
                        { "label": "health:read — 探活（GET /v1/healthz、/v1/readyz）", "value": "health:read" },
                        { "label": "metrics:read — 指标（GET /v1/metrics）", "value": "metrics:read" },
                        { "label": "tunnels:read — 隧道只读（列表、详情、来源名单）", "value": "tunnels:read" },
                        { "label": "tunnels:write — 隧道写（启停、覆盖来源名单）", "value": "tunnels:write" },
                        { "label": "logs:read — 连接日志只读（GET /v1/logs/connections）", "value": "logs:read" },
                        { "label": "audit:read — 审计日志只读（GET /v1/audit）", "value": "audit:read" },
                        { "label": "security:read — 全局安全只读（全局国家名单）", "value": "security:read" },
                        { "label": "security:write — 全局安全写（覆盖全局国家名单）", "value": "security:write" },
                    ]),
                )
                .prop(
                    "hint",
                    "按实体严格独立、不隐含：需要哪些就选哪些。同一实体的 write 不会自动带 read（如只勾 tunnels:write 不能读隧道列表）；需要先读后写请同时勾选对应 read 与 write。write 可启停隧道、改隧道来源名单与全局国家名单，请谨慎授予",
                ),
            Node::new("select")
                .prop("name", "expires_in_days")
                .prop("label", "有效期")
                .prop("defaultValue", DEFAULT_EXPIRES_DAYS)
                .prop(
                    "items",
                    json!([
                        { "label": "90 天（默认）", "value": 90 },
                        { "label": "30 天", "value": 30 },
                        { "label": "180 天", "value": 180 },
                        { "label": "365 天", "value": 365 },
                        { "label": "长期有效（风险自担）", "value": 0 },
                    ]),
                )
                .prop("hint", "到期后令牌自动失效（401）；长期有效泄露后不会过期，只能手动吊销"),
        ])
        .content(
            "actions",
            [
                Node::new("button")
                    .prop("text", "创建令牌")
                    .prop("color", "primary")
                    .action(json!({ "type": "submit" })),
                Node::new("button")
                    .prop("text", "取消")
                    .prop("variant", "outlined")
                    .action(close()),
            ],
        )
        .on(
            "submit",
            json!({
                "actions": [
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "POST",
                                "url": ctx.url("/api/api-tokens"),
                                "data": "${values}",
                            },
                            // 令牌明文只在响应里出现一次：先落到动作作用域，再交给弹窗
                            "assign": "issued",
                            "messages": {
                                "success": "令牌已创建",
                                "error": "创建失败：名称已存在、scope 无效或有效期不合法",
                            },
                        },
                    },
                    // 叠开一次性令牌弹窗（弹窗上面再叠一层）；完成后一次关两层
                    token_dialog(2),
                ],
            }),
        )
}

fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        row_button("吊销", revoke_chain(ctx)).visible_on("${record.status === 'active'}"),
    ])
}

fn revoke_chain(ctx: &UiCtx) -> Value {
    json!([
        confirm(
            "吊销 API 令牌？",
            "吊销立即生效：使用该令牌的脚本/监控下一次请求会收到 401。记录保留以便审计，但不能恢复，只能重新创建。",
            "吊销",
            "error",
        ),
        {
            "type": "request",
            "props": {
                "api": {
                    "method": "POST",
                    "url": ctx.url("/api/api-tokens/${record.id}/revoke"),
                },
                "messages": { "success": "令牌已吊销" },
            },
        },
        { "type": "refreshPage" },
    ])
}

/// 一次性令牌弹窗：`layers` 是完成后要关掉的图层层数（新建流程为 2）
fn token_dialog(layers: usize) -> Value {
    dialog(
        "API 令牌明文",
        json!({
            "token": "${issued.token}",
            "item": "${issued.item}",
        }),
        vec![
            Node::new("alert")
                .prop("type", "warning")
                .prop("variant", "tonal")
                .prop("density", "compact")
                .prop(
                    "text",
                    "令牌只在本次显示：服务端只保存 SHA-256 哈希，关掉就看不到了，只能吊销后重新创建。\n\
                     用法：请求 /v1/* 时加请求头 Authorization: Bearer <令牌>（不要用于登录 Web 管理端）。",
                ),
            code_block("${token}"),
            text("名称：${item.name}").prop("size", "small"),
            text("权限：${item.scopes_text}").prop("size", "small"),
            text("到期：${item.expires_at ? ago(item.expires_at) : '长期有效'}").prop("size", "small"),
        ],
        vec![
            Node::new("button")
                .prop("text", "完成")
                .prop("variant", "outlined")
                .on("click", json!({ "actions": [dismiss_layers(layers)] })),
            button(
                "复制令牌",
                json!({
                    "type": "copy",
                    "props": { "text": "${token}", "message": "令牌已复制" },
                }),
            )
            .prop("prependIcon", "mdi-content-copy"),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    #[test]
    fn table_shows_only_safe_columns_and_never_token_hash() {
        let schema = schema();
        assert_eq!(schema["source"]["url"], "/api/api-tokens");
        // 页头不再有整段说明与重复标题，表格是 body[0]
        assert_eq!(schema["body"].as_array().unwrap().len(), 1);
        let table = &schema["body"][0];
        assert_eq!(table["type"], "query-table");
        assert!(table["props"].get("title").is_none());
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(toolbar.len(), 2, "工具栏 = 刷新 + 新建，不要统计摘要");
        assert_eq!(toolbar[0]["action"]["type"], "refreshPage");
        assert_eq!(toolbar[1]["props"]["text"], "新建令牌");
        let columns = table["props"]["columns"].as_array().unwrap();
        let keys: Vec<&str> = columns.iter().filter_map(|c| c["key"].as_str()).collect();
        for required in [
            "name",
            "scopes",
            "status",
            "expires_at",
            "last_used",
            "created_by",
        ] {
            assert!(keys.contains(&required), "缺列 {required}: {keys:?}");
        }
        let raw = serde_json::to_string(&schema).unwrap();
        assert!(!raw.contains("token_hash"), "Schema 不得引用哈希字段");
    }

    #[test]
    fn create_form_is_event_mode_with_independent_scopes_and_default_expiry() {
        let form = create_form(&UiCtx::new("")).build();
        assert_eq!(form["props"]["submitMode"], "event");
        let body = form["body"].as_array().unwrap();
        let scopes = body
            .iter()
            .find(|node| node["props"]["name"] == "scopes")
            .expect("scopes 字段");
        assert_eq!(scopes["type"], "select");
        assert_eq!(scopes["props"]["multiple"], true);
        let values: Vec<&str> = scopes["props"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["value"].as_str())
            .collect();
        assert_eq!(
            values,
            vec![
                "health:read",
                "metrics:read",
                "tunnels:read",
                "tunnels:write",
                "logs:read",
                "audit:read",
                "security:read",
                "security:write",
            ]
        );
        assert!(
            scopes["props"]["hint"].as_str().unwrap().contains("不隐含"),
            "提示必须写明 scope 严格独立"
        );
        let expires = body
            .iter()
            .find(|node| node["props"]["name"] == "expires_in_days")
            .expect("有效期字段");
        assert_eq!(expires["props"]["defaultValue"], DEFAULT_EXPIRES_DAYS);
        let submit = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        assert_eq!(submit[0]["type"], "request");
        assert_eq!(submit[0]["props"]["api"]["method"], "POST");
        assert_eq!(submit[0]["props"]["api"]["url"], "/api/api-tokens");
        // 创建成功后叠开一次性令牌弹窗
        assert_eq!(submit[1]["type"], "dialog");

        // 页面不再带页头警示；用法与警示集中在一次性令牌弹窗里
        let modal = serde_json::to_string(&token_dialog(2)).unwrap();
        assert!(modal.contains("Bearer"));
        assert!(modal.contains("SHA-256"));
    }

    #[test]
    fn token_dialog_closes_both_layers_and_copy_uses_token() {
        let dialog = token_dialog(2);
        let footer = dialog["content"]["footer"].as_array().unwrap();
        let finish = &footer[0]["onEvent"]["click"]["actions"][0];
        assert_eq!(finish["type"], "parallel");
        assert_eq!(finish["props"]["actions"].as_array().unwrap().len(), 3);
        assert_eq!(footer[1]["action"]["type"], "copy");
        assert_eq!(footer[1]["action"]["props"]["text"], "${token}");
        let body = serde_json::to_string(&dialog["content"]["body"]).unwrap();
        assert!(body.contains("${token}"));
        assert!(body.contains("SHA-256"));
    }
}
