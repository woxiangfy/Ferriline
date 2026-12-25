//! 隧道页「定时」抽屉（17 册 §8）：规则列表 + 新增规则 + 编辑 / 执行 / 启停 / 删除。
//!
//! 不新增菜单页——规则是隧道的附属信息，入口在隧道列表的「定时」列。抽屉内容的数据来自
//! 表格自己的 `source`（`/api/tunnels/${record.id}/schedules`，URL 表达式是 16 册 §2.3
//! 记录过的正规用法）。全站不自刷新：手动刷新与写操作后的刷新都调用表格节点 `id` 的
//! `reload` 指令（`refreshPage` 只重建页面节点，不会重拉抽屉自己的 source）。
//!
//! 嵌套图层只用一层：编辑规则用 `dialog` 从抽屉里的行按钮打开（15.4 的教训是
//! 「抽屉表单的 onSuccess 链里再开图层」会撞 15.2-2/3，行按钮开图层没有这条链）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    close, confirm, dialog, drawer_pct, invoke_reload, mono, muted, muted_if, query_table,
    reload_button, row_actions, row_button, stack,
};

/// 抽屉里规则表节点的 id：写操作后经 `invoke reload` 立即重取列表
const SCHEDULES_TABLE_ID: &str = "tunnel-schedules-table";

/// 写操作收尾：重载抽屉规则表 + 刷新页面（页面隧道列表的定时汇总要跟上）
fn reload_table_and_page() -> Value {
    json!({
        "type": "parallel",
        "props": {
            "actions": [invoke_reload(SCHEDULES_TABLE_ID), { "type": "refreshPage" }],
        },
    })
}

/// 弹窗收尾：关弹窗 + 重载抽屉规则表 + 刷新页面
fn close_dialog_and_reload() -> Value {
    json!({
        "type": "parallel",
        "props": {
            "actions": [
                close(),
                invoke_reload(SCHEDULES_TABLE_ID),
                { "type": "refreshPage" },
            ],
        },
    })
}

/// 「定时」列的修改按钮打开的抽屉（17 册 §8）
///
/// 抽屉占 80vw（视口宽度的 80%）：规则表有五列 + 行操作，460px 会把「表达式 / 接下来」挤成竖排。
/// 规则表不套 card（多一圈边框）：`query-table` 直接做抽屉正文；工具栏刷新与写后刷新都走
/// 节点 `id` 的 `reload` 指令；新增规则走表格工具栏的按钮打开弹窗。
pub(super) fn drawer_action(ctx: &UiCtx) -> Value {
    drawer_pct(
        "定时规则",
        80,
        // 把隧道行带进抽屉作用域：表格 source 与新增弹窗的 URL 都要用 record.id
        json!({ "record": "${record}" }),
        vec![rules_table(ctx).source(ctx.url("/api/tunnels/${record.id}/schedules"))],
        vec![],
    )
}

/// 抽屉里的规则列表（含行操作：编辑 / 执行一次 / 启停 / 删除）
fn rules_table(ctx: &UiCtx) -> Node {
    let columns = json!([
        {
            "key": "action",
            "label": "动作",
            "width": 64,
            "mapping": { "on": "开", "off": "关", "toggle": "翻转" },
        },
        {
            "key": "cron",
            "label": "表达式",
            "width": 130,
            "body": mono("${record.cron}"),
        },
        {
            "key": "next_run_at",
            "label": "下次执行",
            "width": 150,
            "body": text("${record.enabled ? DEFAULT(DATE_FORMAT(record.next_run_at, 'YYYY/MM/DD HH:mm:ss'), '-') : '已停用'}").build(),
        },
        {
            "key": "preview",
            "label": "接下来",
            "body": muted("${record.next_runs_text | join:\"，\"}"),
        },
        {
            "key": "last",
            "label": "上次",
            "body": stack(vec![
                text(last_text_expr()).build(),
                muted_if("${record.last_error || ''}", "${record.last_error}"),
            ]),
        },
    ]);

    query_table(
        columns,
        Some("还没有定时规则"),
        vec![
            reload_button(SCHEDULES_TABLE_ID),
            Node::new("button")
                .prop("text", "新增规则")
                .prop("prependIcon", "mdi-plus")
                .prop("color", "primary")
                .prop("size", "small")
                .on("click", json!([add_dialog(ctx)])),
        ],
    )
    // source 直接挂表格（抽屉正文没有 card 可挂）；同节点不再写 `items`——
    // 1.9.5 契约：source 存在时 items 被忽略（SOURCE_ITEMS_IGNORED）
    .id(SCHEDULES_TABLE_ID)
    .prop("rowKey", "id")
    .prop("density", "compact")
    .content(
        "rowActions",
        [row_actions(vec![
            row_button("编辑", json!([edit_dialog(ctx)])),
            row_button(
                "执行一次",
                json!([
                    confirm(
                        "立即执行这条规则？",
                        "按动作开关一次隧道，用于验证；不影响下次执行时间。",
                        "执行",
                        "info",
                    ),
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "POST",
                                "url": ctx.url("/api/schedules/${record.id}/run"),
                            },
                            "messages": { "success": "已执行" },
                        },
                    },
                    reload_table_and_page(),
                ]),
            ),
            row_button(
                "停用",
                json!([
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "PATCH",
                                "url": ctx.url("/api/schedules/${record.id}"),
                                "data": { "enabled": false },
                            },
                            "messages": { "success": "已停用（规则保留，不再执行）" },
                        },
                    },
                    reload_table_and_page(),
                ]),
            )
            .visible_on("${record.enabled}"),
            row_button(
                "启用",
                json!([
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "PATCH",
                                "url": ctx.url("/api/schedules/${record.id}"),
                                "data": { "enabled": true },
                            },
                            "messages": { "success": "已启用" },
                        },
                    },
                    reload_table_and_page(),
                ]),
            )
            .visible_on("${!record.enabled}"),
            row_button(
                "删除",
                json!([
                    confirm(
                        "删除这条定时规则？",
                        "只删规则，不改变隧道当前的启用状态；此操作不可撤销。",
                        "删除",
                        "error",
                    ),
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "DELETE",
                                "url": ctx.url("/api/schedules/${record.id}"),
                            },
                            "messages": { "success": "已删除" },
                        },
                    },
                    reload_table_and_page(),
                ]),
            )
            .prop("color", "error"),
        ])],
    )
}

/// 「上次」一列的主行：执行结果 + 相对时间；从未执行显示占位
fn last_text_expr() -> String {
    "${record.last_result === 'error' ? '失败 ' + FILTER(record.last_run_at, 'ago') : \
     (record.last_result ? 'ok ' + FILTER(record.last_run_at, 'ago') : '从未执行')}"
        .to_string()
}

/// 新增规则：抽屉页脚按钮打开弹窗，POST 到当前隧道的规则集合
///
/// 弹窗叠在「定时规则」抽屉上面；成功后关弹窗、重载抽屉规则表并刷新页面
fn add_dialog(ctx: &UiCtx) -> Value {
    dialog(
        "新增定时规则",
        json!({ "record": "${record}" }),
        vec![Node::new("form")
            .prop("layout", "grid")
            .prop("columns", 2)
            .prop("actionsAlign", "end")
            // 内核 api 模式只提交 dirty 字段：没动过的下拉 / 开关不会进请求体。
            // 后端 `action` 是必填字段，所以用表单组件属性 `initialValues`（字面量对象）
            // 把界面默认值写进表单值；节点级 `data` 只进作用域，不会随提交发出
            // （1.9.5 实测请求体缺 `action` → 后端 422）。
            .prop("initialValues", json!({ "action": "off", "enabled": true }))
            .prop(
                "api",
                json!({ "method": "POST", "url": ctx.url("/api/tunnels/${record.id}/schedules") }),
            )
            .prop("successMessage", "规则已创建")
            .body(schedule_fields())
            .content(
                "actions",
                [
                    Node::new("button")
                        .prop("text", "取消")
                        .prop("variant", "outlined")
                        .action(super::super::parts::close()),
                    Node::new("button")
                        .prop("text", "创建")
                        .prop("color", "primary")
                        .action(json!({ "type": "submit" })),
                ],
            )
            .prop("onSuccess", json!([close_dialog_and_reload()]))],
        vec![],
    )
}

/// 动作 / 表达式 / 备注 / 启用 四个字段（新增与编辑共用）
fn schedule_fields() -> Vec<Node> {
    vec![
        super::super::parts::half(
            Node::new("select")
                .prop("name", "action")
                .prop("label", "动作")
                .prop("required", true)
                .prop("defaultValue", "off")
                .data_items(json!([
                        { "label": "开启隧道", "value": "on" },
                        { "label": "关闭隧道", "value": "off" },
                        { "label": "翻转（开↔关）", "value": "toggle" },
                    ]))
                .prop("hint", "表达营业时间窗口建议「开」+「关」两条规则"),
        ),
        super::super::parts::half(
            Node::new("input-text")
                .prop("name", "cron")
                .prop("label", "cron 表达式")
                .prop("required", true)
                .prop("maxlength", 128)
                .prop("placeholder", "0 18 * * *")
                .prop(
                    "hint",
                    "5 段（分 时 日 月 周）或 6 段（最前加秒）；如 0 9 * * 1-5 = 工作日 9:00",
                )
                .prop(
                    "rules",
                    json!({
                        "pattern": { "pattern": "^[0-9*,:\\-/@ ]+$", "full": true, "message": "表达式只能包含数字与 * , : - / @" },
                    }),
                ),
        ),
        Node::new("input-text")
            .prop("name", "note")
            .prop("label", "备注")
            .prop("maxlength", 200)
            .prop("placeholder", "例如：营业结束"),
        super::super::parts::half(
            Node::new("switch")
                .prop("name", "enabled")
                .prop("label", "启用")
                .prop("defaultValue", true)
                .prop("color", "primary")
                .prop("hideDetails", "auto"),
        ),
    ]
}

/// 编辑规则：从抽屉行按钮打开的对话框（PATCH，带出原值；不能改归属隧道）
fn edit_dialog(ctx: &UiCtx) -> Value {
    dialog(
        "编辑定时规则",
        json!({ "record": "${record}" }),
        vec![
            Node::new("form")
                .prop("layout", "grid")
                .prop("columns", 2)
                // 初值走节点级 data：initialValues 不接受字符串表达式（16 册 §19.2）
                .data(json!("${record}"))
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/schedules/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存")
                .prop("actionsAlign", "end")
                .body(schedule_fields())
                .content(
                    "actions",
                    [
                        Node::new("button")
                            .prop("text", "取消")
                            .prop("variant", "outlined")
                            .action(super::super::parts::close()),
                        Node::new("button")
                            .prop("text", "保存")
                            .prop("color", "primary")
                            .action(json!({ "type": "submit" })),
                    ],
                )
                .prop("onSuccess", json!([close_dialog_and_reload()])),
        ],
        vec![],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawer() -> Value {
        drawer_action(&UiCtx::new(""))
    }

    /// 抽屉 body[0] 是带 source 的 query-table（不再套 card）
    fn table_node(schema: &Value) -> &Value {
        &schema["content"]["body"][0]
    }

    /// 工具栏里「新增规则」按钮打开的新增弹窗
    fn add_dialog(schema: &Value) -> &Value {
        let toolbar = table_node(schema)["content"]["toolbar"]
            .as_array()
            .expect("规则表有工具栏");
        let button = toolbar
            .iter()
            .find(|node| node["props"]["text"] == "新增规则")
            .expect("工具栏有新增规则按钮");
        &button["onEvent"]["click"][0]
    }

    fn row_buttons(schema: &Value) -> Vec<Value> {
        table_node(schema)["content"]["rowActions"][0]["body"]
            .as_array()
            .expect("规则表有行操作")
            .clone()
    }

    fn chain(button: &Value) -> Vec<Value> {
        button["onEvent"]["click"]["actions"]
            .as_array()
            .unwrap_or_else(|| panic!("按钮没有动作链：{}", button["props"]["text"]))
            .clone()
    }

    fn field_names(form: &Value) -> Vec<String> {
        form["body"]
            .as_array()
            .expect("表单有字段")
            .iter()
            .map(|node| node["props"]["name"].as_str().unwrap_or("?").to_string())
            .collect()
    }

    #[test]
    fn drawer_is_wide_and_add_rule_is_a_dialog() {
        let schema = drawer();
        assert_eq!(schema["type"], "drawer");
        // 80vw：1.9.6 的图层壳下百分数宽度会退化成按内容收缩，必须用视口单位
        assert_eq!(schema["props"]["width"], "80vw");
        // 隧道行作用域传进来：表格 source 与新增表单都靠 record.id
        assert_eq!(schema["props"]["data"]["record"], "${record}");
        let table = table_node(&schema);
        assert_eq!(table["type"], "query-table");
        // source 与 items 不能同节点（1.9.5 契约 SOURCE_ITEMS_IGNORED）
        assert!(
            table["props"].get("items").is_none(),
            "1.9.7 起不再有 props.items"
        );
        assert_eq!(
            table["source"]["url"],
            "/api/tunnels/${record.id}/schedules"
        );
        assert_eq!(table["id"], "tunnel-schedules-table");
        assert!(
            table["source"].get("autoRefresh").is_none(),
            "抽屉列表不再自刷新"
        );
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(toolbar.len(), 2, "工具栏 = 刷新 + 新增规则");
        assert_eq!(toolbar[0]["props"]["text"], "刷新");
        assert_eq!(toolbar[0]["action"]["type"], "invoke");
        assert_eq!(
            toolbar[0]["action"]["props"]["component"],
            "tunnel-schedules-table"
        );
        assert_eq!(toolbar[0]["action"]["props"]["command"], "reload");
        // 新增规则是工具栏按钮 → 弹窗（不是列表下面的折叠表单）
        let open = add_dialog(&schema);
        assert_eq!(open["type"], "dialog");
        assert_eq!(open["content"]["body"][0]["type"], "form");
        assert!(
            !serde_json::to_string(table).unwrap().contains("collapse"),
            "抽屉里不再有折叠表单"
        );
    }

    #[test]
    fn rule_form_posts_to_the_tunnel_scope() {
        let schema = drawer();
        let form = &add_dialog(&schema)["content"]["body"][0];
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["api"]["method"], "POST");
        assert_eq!(
            form["props"]["api"]["url"],
            "/api/tunnels/${record.id}/schedules"
        );
        for required in ["action", "cron", "note", "enabled"] {
            assert!(
                field_names(form).contains(&required.to_string()),
                "缺字段 {required}"
            );
        }
        // enabled 默认勾上：新建规则不该被静默停用
        let switch = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "enabled")
            .unwrap();
        assert_eq!(switch["props"]["defaultValue"], true);
        // api 模式只提交 dirty 字段：默认值必须写进表单 `props.initialValues`，
        // 否则用户不改下拉时请求体缺 `action`，后端 422、界面只显示笼统的失败提示。
        // 节点级 `data` 只进作用域，不会把初值带进提交载荷。
        assert!(form.get("data").is_none());
        assert_eq!(form["props"]["initialValues"]["action"], "off");
        assert_eq!(form["props"]["initialValues"]["enabled"], true);
        // 成功后关弹窗 + 刷新页面（parallel 避免 close 截断动作链）
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
    }

    #[test]
    fn row_actions_cover_the_lifecycle() {
        let buttons = row_buttons(&drawer());
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["编辑", "执行一次", "停用", "启用", "删除"]);
        // 执行一次：先确认，POST /run（不推进 next_run_at 的语义在服务端）
        let run = chain(&buttons[1]);
        assert_eq!(run[0]["type"], "confirm");
        assert_eq!(run[1]["props"]["api"]["method"], "POST");
        assert!(
            run[1]["props"]["api"]["url"]
                .as_str()
                .unwrap()
                .contains("/run")
        );
        // 启停互斥
        assert_eq!(buttons[2]["visibleOn"], "${record.enabled}");
        assert_eq!(buttons[3]["visibleOn"], "${!record.enabled}");
        // 删除是红色确认 + DELETE
        let delete = chain(&buttons[4]);
        assert_eq!(delete[0]["props"]["color"], "error");
        assert_eq!(delete[1]["props"]["api"]["method"], "DELETE");
        // 写操作后靠节点 reload 重取列表（不再定时自刷新），并刷新页面汇总
        let last = &delete[2];
        assert_eq!(last["type"], "parallel");
        assert_eq!(last["props"]["actions"][0]["type"], "invoke");
        assert_eq!(
            last["props"]["actions"][0]["props"]["component"],
            "tunnel-schedules-table"
        );
        assert_eq!(last["props"]["actions"][0]["props"]["command"], "reload");
        assert_eq!(last["props"]["actions"][1]["type"], "refreshPage");
    }

    #[test]
    fn edit_dialog_patches_the_rule_itself() {
        let buttons = row_buttons(&drawer());
        let edit = &chain(&buttons[0])[0];
        assert_eq!(edit["type"], "dialog");
        let form = &edit["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/schedules/${record.id}");
        // 初值走节点级 data（initialValues 不接受字符串表达式）
        assert_eq!(form["data"], "${record}");
        assert!(form["props"].get("initialValues").is_none());
        // 编辑复用同一组字段；收尾并发（close 截断动作链）
        assert!(field_names(form).contains(&"cron".to_string()));
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
    }
}
