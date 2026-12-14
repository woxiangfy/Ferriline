//! 客户端页：接入身份、凭据与单机策略。
//!
//! P1 只有列表；P2 起写操作也搬过来：新建（含接入码展示与复制）、改名 / 备注、启停、删除、
//! 重新签发接入码。Schema 只描述形状，数据仍然来自 `/api/clients`——写操作走同一个 REST，
//! 不新增接口，因此两套界面的行为不会分叉。
//!
//! 写操作的三条约定（16 册 §15）：
//!
//! 1. `action` 是**节点级**能力，不进 `props`（见 [`super::super::node::Node::action`]）；
//! 2. 成功后一律 `refreshPage`：页面 `source` 是唯一数据来源，不手工往表里塞行；
//! 3. 破坏性操作先 `confirm`，取消即中止整条链（不需要写 `onError`）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    button, chip, close, code_block, confirm, dialog, dismiss, drawer, mono, muted_if, row_actions,
    row_button, stack, table,
};

/// 与旧页同频：在线状态与 RTT 都是 15s 刷新一次
const REFRESH_MS: u64 = 15_000;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "id",
            "label": "ID",
            "width": 70,
            "body": mono("${'#' + record.id}")
        },
        {
            "key": "name",
            "label": "名称",
            "width": 180,
            "body": stack(vec![
                text("${record.local ? '服务端自身' : record.name}").build(),
                // 内置归属不显示备注：名称 + 「服务端直连目标」已说清楚（与经典界面同口径）。
                // 这一条是用户明确要求过的，别「顺手」加回来。
                muted_if("${record.remark}", "${!record.local && record.remark}"),
            ]),
        },
        {
            "key": "status",
            "label": "状态",
            "width": 100,
            "filterable": true,
            // `mapping` 同时干两件事：给筛选漏斗提供候选值，给非 body 场景兜底文案
            "mapping": { "local": "内置", "online": "在线", "offline": "离线", "disabled": "已停用" },
            "body": chip(
                "${record.status === 'local' ? '内置' : (record.status === 'online' ? '在线' : (record.status === 'offline' ? '离线' : '已停用'))}",
                "${record.status === 'local' ? 'info' : (record.status === 'online' ? 'success' : (record.status === 'offline' ? 'medium' : 'warning'))}",
            ),
        },
        {
            "key": "tunnels",
            "label": "隧道",
            "width": 70,
            "align": "end",
            "body": text("${fmtNum(record.tunnels)}").build(),
        },
        {
            "key": "carriers",
            "label": "接入方式",
            "body": mono("${record.local ? '服务端直连目标' : methodList(record.carriers, record.last_carrier)}"),
        },
        {
            "key": "client_hostname",
            "label": "主机 / 版本",
            "width": 150,
            "body": stack(vec![
                text("${record.client_hostname || (record.local ? '本进程' : '未接入过')}").build(),
                muted_if("${record.client_version}", "${record.client_version}"),
            ]),
        },
        {
            "key": "last_peer",
            "label": "IP 地址",
            "width": 150,
            "body": mono("${peerIp(record.last_peer) || '-'}"),
        },
        {
            "key": "rtt_ms",
            "label": "延迟",
            "width": 90,
            "align": "end",
            "body": text("${record.rtt_ms ? record.rtt_ms + ' ms' : '-'}").build(),
        },
        {
            "key": "token_expires_at",
            "label": "凭据到期",
            "width": 110,
            "body": text("${record.local ? '不适用' : (record.token_expires_at ? ago(record.token_expires_at) : '不限')}").build(),
        }
    ]);

    let body = vec![
        // 折叠卡：`items` 是节点级字段（写进 props 不生效），所以整块直接给 JSON
        Node::from(json!({
            "type": "collapse",
            "items": [{ "key": "new", "title": "新建客户端", "body": [create_form(ctx).build()] }],
            "testId": "clients-create",
        })),
        Node::new("card")
            .prop("title", "客户端")
            .prop("subtitle", "${clientsSummary(items)}")
            .body([table(columns, Some("还没有登记任何客户端"))
                .prop("items", "${items}")
                .prop("rowKey", "id")
                .content("rowActions", [row_actions_cell(ctx)])
                .test_id("clients-table")])
            .test_id("clients-card"),
    ];

    Node::new("page")
        .source_with(json!({
            "url": ctx.url("/api/clients"),
            "autoRefresh": REFRESH_MS,
        }))
        .body(body)
        .build()
}

/// 行操作：接入码 / 编辑 / 停用或启用 / 删除
///
/// 内置「服务端自身」没有凭据、也不能停用删除，所以整排按钮都按 `record.local` 收起来——
/// 这与经典界面 `openClientActions` 的判断同源，只是在 Schema 里用 `visibleOn` 表达。
fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        row_button(
            "接入码",
            json!([
                {
                    "type": "request",
                    "props": {
                        "api": { "method": "GET", "url": ctx.url("/api/clients/${record.id}/enroll") },
                        "assign": "issued",
                        "messages": { "success": "已签发新接入码" },
                    },
                },
                invite_dialog("接入码", "${record.name}"),
            ]),
        )
        .visible_on("${!record.local}"),
        row_button("编辑", json!([edit_action(ctx)])).visible_on("${!record.local}"),
        row_button(
            "停用",
            json!([
                confirm(
                    "停用这台客户端？",
                    "在线会话会被立即断开；隧道保留，重新启用后客户端重连即恢复。",
                    "停用",
                    "warning",
                ),
                {
                    "type": "request",
                    "props": {
                        "api": {
                            "method": "PATCH",
                            "url": ctx.url("/api/clients/${record.id}"),
                            "data": { "enabled": false },
                        },
                        "messages": { "success": "已停用" },
                    },
                },
                { "type": "refreshPage" },
            ]),
        )
        .visible_on("${!record.local && record.enabled}"),
        row_button(
            "启用",
            json!([
                {
                    "type": "request",
                    "props": {
                        "api": {
                            "method": "PATCH",
                            "url": ctx.url("/api/clients/${record.id}"),
                            "data": { "enabled": true },
                        },
                        "messages": { "success": "已启用" },
                    },
                },
                { "type": "refreshPage" },
            ]),
        )
        .visible_on("${!record.local && !record.enabled}"),
        row_button(
            "删除",
            json!([
                confirm(
                    "删除这台客户端？",
                    "它的隧道会一起删除，已接入的会话立即断开。服务端只保存 token 哈希，删除后无法恢复。",
                    "删除",
                    "error",
                ),
                {
                    "type": "request",
                    "props": {
                        "api": { "method": "DELETE", "url": ctx.url("/api/clients/${record.id}") },
                        "messages": { "success": "已删除" },
                    },
                },
                { "type": "refreshPage" },
            ]),
        )
        .prop("color", "error")
        .visible_on("${!record.local}"),
    ])
}

/// 新建：内联折叠卡里的表单（不占图层）
///
/// 为什么不用抽屉：创建成功后要把接入码显示出来，而 `assign` 只在动作链里可见，
/// 只能再开一个弹窗；可 `close` 一旦执行就会收掉整条链，没法「先关弹窗再关抽屉」。
/// 表单内联 + 单个弹窗是这套能力下唯一干净的组合——收尾只剩一次 `close`。
fn create_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        // 判重清单来自列表接口（`names`），放在表单作用域里给字段规则读
        .data_exp("taken", json!("${names}"))
        // 事件模式：提交交给我们编排，才能把响应里的接入码拿出来展示
        .prop("submitMode", "event")
        .prop("actionsAlign", "end")
        .body([name_field(), remark_field()])
        .content(
            "actions",
            [
                Node::new("button")
                    .prop("text", "创建")
                    .prop("color", "primary")
                    .action(json!({ "type": "submit" })),
                Node::new("button")
                    .prop("text", "重置")
                    .prop("variant", "outlined")
                    .action(json!({ "type": "reset" })),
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
                                "url": ctx.url("/api/clients"),
                                // 提交事件的作用域里只有 `values`（表单字段集合），没有单独的 ${name}
                                "data": "${values}",
                            },
                            // 接入码只在响应里出现一次：先落到动作作用域，再交给弹窗
                            "assign": "issued",
                            "messages": {
                                "success": "客户端已创建",
                                // 内核拿不到 4xx 的响应体，讲清常见原因比一句「操作失败」有用
                                "error": "创建失败：名称重复、数量达上限或没有可用的接入点",
                            },
                        },
                    },
                    invite_dialog("接入码", "${issued.client.name}"),
                ],
            }),
        )
}

/// 编辑：只改名称与备注，启停走行上的按钮（两件事分开，误点成本不同）
fn edit_action(ctx: &UiCtx) -> Value {
    drawer(
        "编辑客户端",
        json!({ "record": "${record}", "taken": "${names}", "original": "${record.name}" }),
        vec![
            Node::new("form")
                // 行作用域里的 record 直接当初始值
                .prop("initialValues", "${record}")
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/clients/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存")
                .prop("actionsAlign", "end")
                .body([
                    name_field(),
                    Node::new("textarea")
                        .prop("name", "remark")
                        .prop("label", "备注")
                        .prop("rows", 2),
                ])
                .content(
                    "actions",
                    [
                        Node::new("button")
                            .prop("text", "取消")
                            .prop("variant", "outlined")
                            .action(close()),
                        Node::new("button")
                            .prop("text", "保存")
                            .prop("color", "primary")
                            .action(json!({ "type": "submit" })),
                    ],
                )
                .prop("onSuccess", json!([dismiss()])),
        ],
        vec![],
    )
}

/// 接入码弹窗：行上的「重新签发」用它（新建走抽屉内的两态切换，不需要多一层）
fn invite_dialog(title: &str, client_expr: &str) -> Value {
    dialog(
        title,
        json!({
            "code": "${issued.invite}",
            "hint": "${issued.server_hint}",
            "client": client_expr,
        }),
        invite_panel("${client}"),
        vec![
            Node::new("button")
                // 不叫「关闭」：图层右上角本来就有一个 title/aria-label 都是「关闭」的 ×
                .prop("text", "完成")
                .prop("variant", "outlined")
                .on("click", json!({ "actions": [dismiss()] })),
            copy_invite_button(),
        ],
    )
}

/// 接入码内容块：两态抽屉与弹窗共用，靠作用域里的 `${code}` / `${hint}` / `${client}`
fn invite_panel(client_expr: &str) -> Vec<Node> {
    vec![
        Node::new("alert")
            .prop("type", "info")
            .prop("variant", "tonal")
            .prop("density", "compact")
            .prop(
                "text",
                concat!(
                    "接入码只在本次显示：服务端只保存哈希，关掉就看不到了，只能重新签发。",
                    "\n客户端启动时用它接入；同一串里已含地址与证书指纹，不需要再手工填。"
                ),
            ),
        code_block("${code}"),
        Node::from(muted_if("端口提示：${hint}", "${hint}")),
        text(format!("归属：{client_expr}")).prop("size", "small"),
    ]
}

fn copy_invite_button() -> Node {
    button(
        "复制接入码",
        json!({
            "type": "copy",
            "props": { "text": "${code}", "message": "接入码已复制" },
        }),
    )
    .prop("prependIcon", "mdi-content-copy")
}

/// 名称字段：与 `/api/clients` 的校验同口径（非空、≤ 64 字符）
fn remark_field() -> Node {
    Node::new("textarea")
        .prop("name", "remark")
        .prop("label", "备注")
        .prop("rows", 2)
        .prop("placeholder", "可选：归属、位置或用途")
}

fn name_field() -> Node {
    Node::new("input-text")
        .prop("name", "name")
        .prop("label", "名称")
        .prop("required", true)
        .prop("maxlength", 64)
        .prop("counter", 64)
        // 提交前判重：`taken` 是列表接口给的名称清单，`original` 是本次编辑的原名
        // （改名成自己不算重名）。服务端仍是唯一裁决者，这里只是把最常见的失败提前。
        .prop(
            "rules",
            json!({
                "validator": "${!ARRAY_CONTAINS(taken, value) || value === original}",
                "messages": { "validator": "这个名称已被占用，换一个" },
            }),
        )
        .prop("placeholder", "例如：客厅 NAS")
        .prop(
            "hint",
            "用于在列表与日志里识别这台机器；与已有名称重复会被拒绝",
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 表格节点：`body[0]` 是新建折叠卡，`body[1]` 是列表卡片
    fn table_node(schema: &Value) -> &Value {
        &schema["body"][1]["body"][0]
    }

    fn row_buttons(schema: &Value) -> Vec<Value> {
        table_node(schema)["content"]["rowActions"][0]["body"]
            .as_array()
            .expect("表格 rowActions 里有一排按钮")
            .clone()
    }

    fn chain(button: &Value) -> Vec<Value> {
        button["onEvent"]["click"]["actions"]
            .as_array()
            .unwrap_or_else(|| panic!("按钮没有动作链：{}", button["props"]["text"]))
            .clone()
    }

    /// 新建表单：折叠卡里的第一个节点
    fn create_form(schema: &Value) -> &Value {
        &schema["body"][0]["items"][0]["body"][0]
    }

    #[test]
    fn create_form_is_inline_and_never_leaves_a_layer_open() {
        let schema = schema();
        let form = create_form(&schema);
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["submitMode"], "event");
        // 判重清单是节点级 dataExp（写进 props 不生效）
        assert_eq!(form["dataExp"]["taken"], "${names}");
        assert!(form["props"].get("dataExp").is_none());
        let submit = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        assert_eq!(submit[0]["type"], "request");
        assert_eq!(submit[0]["props"]["api"]["method"], "POST");
        assert_eq!(submit[0]["props"]["api"]["url"], "/api/clients");
        // 提交事件的作用域里只有 `values`
        assert_eq!(submit[0]["props"]["api"]["data"], "${values}");
        assert_eq!(submit[0]["props"]["assign"], "issued");
        assert_eq!(submit[1]["type"], "dialog");
        // 只开一层：表单不在图层里，收尾才不会被 `close` 打断
        assert_eq!(schema["content"].get("actions"), None);
    }

    #[test]
    fn name_field_rejects_taken_names_locally() {
        let schema = schema();
        let form = create_form(&schema);
        let rule = &form["body"][0]["props"]["rules"];
        // 改名成自己不算重名：`original` 是本次编辑的原名
        assert_eq!(
            rule["validator"],
            "${!ARRAY_CONTAINS(taken, value) || value === original}"
        );
        assert!(
            rule["messages"]["validator"]
                .as_str()
                .unwrap()
                .contains("占用")
        );
    }

    #[test]
    fn row_actions_hide_on_builtin_and_never_put_action_in_props() {
        let buttons = row_buttons(&schema());
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["接入码", "编辑", "停用", "启用", "删除"]);
        for button in &buttons {
            assert!(!chain(button).is_empty(), "空动作链等于没按钮");
            assert!(
                button["props"].get("action").is_none(),
                "action 写进 props 不生效：{}",
                button["props"]["text"]
            );
            assert!(
                button["props"].get("onEvent").is_none(),
                "onEvent 是节点级能力：{}",
                button["props"]["text"]
            );
            // 内置「服务端自身」没有凭据、也不能停用删除
            let gate = button["visibleOn"]
                .as_str()
                .expect("每个行操作都要有 visibleOn");
            assert!(
                gate.contains("record.local"),
                "行操作没按内置归属收敛：{gate}"
            );
        }
        // 停用 / 启用互斥：一条看 enabled，另一条看 !enabled
        assert!(
            buttons[2]["visibleOn"]
                .as_str()
                .unwrap()
                .contains("record.enabled")
        );
        assert!(
            buttons[3]["visibleOn"]
                .as_str()
                .unwrap()
                .contains("!record.enabled")
        );
    }

    #[test]
    fn mutations_hit_rest_and_refresh_afterwards() {
        let buttons = row_buttons(&schema());
        // 删除：先确认再请求，最后整页刷新（列表只有一个数据源）
        let delete = chain(&buttons[4]);
        assert_eq!(delete[0]["type"], "confirm");
        assert_eq!(delete[0]["props"]["color"], "error");
        assert_eq!(delete[1]["props"]["api"]["method"], "DELETE");
        assert_eq!(
            delete[1]["props"]["api"]["url"],
            "/api/clients/${record.id}"
        );
        assert_eq!(delete[2]["type"], "refreshPage");
        // 停用也要确认（会踢掉在线会话）
        let disable = chain(&buttons[2]);
        assert_eq!(disable[0]["type"], "confirm");
        assert_eq!(disable[1]["props"]["api"]["data"]["enabled"], false);
        // 编辑走抽屉表单，成功后「关图层 + 刷新」必须并发（串行会被 close 截断）
        let edit = &chain(&buttons[1])[0];
        assert_eq!(edit["type"], "drawer");
        let form = &edit["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["initialValues"], "${record}");
        assert_eq!(
            form["props"]["onSuccess"][0]["props"]["actions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn invite_dialog_shows_code_once_and_can_copy_it() {
        let buttons = row_buttons(&schema());
        let dialog = &chain(&buttons[0])[1];
        assert_eq!(dialog["type"], "dialog");
        // 接入码由动作作用域带进图层，不在 Schema 里留字面量
        assert_eq!(dialog["props"]["data"]["code"], "${issued.invite}");
        let text = serde_json::to_string(&dialog["content"]["body"]).unwrap();
        assert!(text.contains("${code}"), "弹窗要展示接入码本身");
        let footer = dialog["content"]["footer"].as_array().unwrap();
        assert_eq!(footer[1]["action"]["type"], "copy");
        assert_eq!(footer[1]["action"]["props"]["text"], "${code}");
        // 收尾只按一次：关闭与刷新并发
        assert_eq!(
            footer[0]["onEvent"]["click"]["actions"][0]["type"],
            "parallel"
        );
    }
}
