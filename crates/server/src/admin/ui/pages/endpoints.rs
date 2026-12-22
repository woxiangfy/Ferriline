//! 接入点页：监听端口与它允许的接入方式，含增删改与手动重载。
//!
//! 两条原则：
//!
//! 1. **保存即重建监听**，不需要重启进程（ADR-014）；重载失败的接入点在「状态」列显示
//!    「未监听」，实际监听的地址以监管器为准（`active_listen`）——期望态与运行态不一致
//!    是最难查的一类问题，所以两列都摆出来。
//! 2. 方式列表按位勾选，空列表在服务端会被拒绝（启用状态下没有方式等于绑了个没人能连的端口）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chain_button, clip_mono, clip_muted, close, confirm, dialog, dismiss, drawer,
    footer_cancel_save, half, persistent, query_table, refresh_button, row_actions, row_button,
    search_field, search_panel, stack_w, status,
};

/// 接入点变化由管理面写接口触发，页面不再定时自刷新
pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "name",
            "label": "名称",
            "width": 200,
            // 表头放大镜：名称包含
            "searchable": search_panel(vec![search_field("name", "名称包含")]),
            "body": stack_w(vec![
                clip_mono("${record.name}", 184),
                clip_muted("${record.active_listen ? '实际监听 ' + record.active_listen : '尚未监听'}", 184),
            ], 184),
        },
        {
            "key": "listen",
            "label": "监听地址",
            "width": 180,
            "searchable": search_panel(vec![search_field("listen", "监听地址包含")]),
            "body": clip_mono("${record.listen}", 164),
        },
        {
            "key": "methods",
            "label": "接入方式",
            // 宽度写足：表格是自动布局，没给宽度的那一列会和「操作」列平分剩余空间
            // （实测「操作」被撑到 387px），按钮被拉得老远
            "width": 420,
            "body": text("${methodList(record.methods, '') || '-'}").build(),
        },
        {
            "key": "status",
            "label": "状态",
            "width": 110,
            // 表头漏斗按去重值多选；mapping 同时给选项文案
            "filterable": true,
            "mapping": { "running": "生效中", "stopped": "未监听", "disabled": "已停用" },
            "body": status("${record.status}", json!({
                "running": { "text": "生效中", "color": "success" },
                "stopped": { "text": "未监听", "color": "warning" },
                "disabled": { "text": "已停用", "color": "secondary" }
            })),
        }
    ]);

    // 页面标题由顶栏路由 meta 承担；原页头警示里的「改动会断开在线会话」移到编辑抽屉的
    // 监听地址字段 hint（改动场景就在抽屉里看得到），不再在列表页占一大段；
    // 页级动作（重载监听 / 换握手路径）与列表工具（刷新 / 新增）并进表格工具栏同一行，
    // 不再挂 `page.content.actions` 多占一整行；不再放统计摘要
    let body = vec![
        query_table(
            columns,
            Some("还没有接入点，服务端不会接受任何客户端接入"),
            vec![
                refresh_button(),
                reload_button(ctx),
                rotate_path_button(ctx),
                create_button(ctx),
            ],
        )
        // 监听地址列的筛选在列定义的 `searchable` 里
        .data_exp_items("${items}")
        .prop("rowKey", "id")
        .content("rowActions", [row_actions_cell(ctx)])
        .test_id("endpoints-table"),
    ];

    Node::new("page")
        // 列表不自刷新：刷新按钮在表格工具栏里
        .source(ctx.url("/api/endpoints"))
        .body(body)
        .build()
}

/// 行操作：编辑 / 停用或启用 / 删除
fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        row_button("编辑", json!([edit_action(ctx)])),
        row_button(
            "停用",
            json!([
                confirm(
                    "停用这个接入点？",
                    "这个端口立即停止监听，正连着的客户端会被断开；配置保留，重新启用即恢复。",
                    "停用",
                    "warning",
                ),
                {
                    "type": "request",
                    "props": {
                        "api": {
                            "method": "PATCH",
                            "url": ctx.url("/api/endpoints/${record.id}"),
                            // 只发要改的字段：监听地址与方式沿用库里的值
                            "data": { "enabled": false },
                        },
                        "messages": { "success": "已停用并要求重建监听" },
                    },
                },
                { "type": "refreshPage" },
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
                            "url": ctx.url("/api/endpoints/${record.id}"),
                            "data": { "enabled": true },
                        },
                        "messages": { "success": "已启用并要求重建监听" },
                    },
                },
                { "type": "refreshPage" },
            ]),
        )
        .visible_on("${!record.enabled}"),
        row_button(
            "删除",
            json!([
                confirm(
                    "删除这个接入点？",
                    "端口立即释放，仍在使用该端口的客户端会断开；删除后无法恢复。",
                    "删除",
                    "error",
                ),
                {
                    "type": "request",
                    "props": {
                        "api": { "method": "DELETE", "url": ctx.url("/api/endpoints/${record.id}") },
                        "messages": { "success": "已删除并要求重建监听" },
                    },
                },
                { "type": "refreshPage" },
            ]),
        )
        .prop("color", "error"),
    ])
}

/// 新建入口：表格工具栏按钮 → 弹窗表单（所有新增动作一律弹窗）
fn create_button(ctx: &UiCtx) -> Node {
    chain_button("新增接入点", json!([create_dialog(ctx)]))
        .prop("prependIcon", "mdi-plus")
        .prop("size", "small")
        .test_id("endpoints-create")
}

/// 新建弹窗：名称 + 监听地址 + 方式；保存后立即重建监听
fn create_dialog(ctx: &UiCtx) -> Value {
    dialog("新增接入点", json!({}), vec![create_form(ctx)], vec![])
}

/// 新建表单：名称 + 监听地址 + 方式
fn create_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        .prop("layout", "grid")
        .prop("columns", 2)
        .prop("actionsAlign", "end")
        .prop(
            "api",
            json!({ "method": "POST", "url": ctx.url("/api/endpoints") }),
        )
        .prop("successMessage", "接入点已创建，监听已重建")
        .prop(
            "errorMessage",
            "创建失败：名称重复、监听地址非法，或勾选的接入方式不可用",
        )
        .body([
            Node::new("input-text")
                .prop("name", "name")
                .prop("label", "名称")
                .prop("required", true)
                .prop("maxlength", 64)
                .prop("placeholder", "例如：公网 443")
                .prop("hint", "仅用于标识，不参与连接"),
            Node::new("input-text")
                .prop("name", "listen")
                .prop("label", "监听地址")
                .prop("required", true)
                .prop("placeholder", "0.0.0.0:443")
                .prop(
                    "hint",
                    "形如 0.0.0.0:443；填 [::]:443 可同时监听 IPv4/IPv6（双栈）。端口被占用时状态列会显示「未监听」",
                ),
            // 方式多选跨满整行：`style` 是节点级能力，不进 props
            Node::new("wrapper")
                .style(json!({ "gridColumn": "1 / -1" }))
                .body([methods_field()]),
        ])
        .content(
            "actions",
            [
                Node::new("button")
                    .prop("text", "添加并监听")
                    .prop("color", "primary")
                    .action(json!({ "type": "submit" })),
                Node::new("button")
                    .prop("text", "取消")
                    .prop("variant", "outlined")
                    .action(close()),
            ],
        )
        // 弹窗里的表单：成功后关弹窗 + 刷新必须并发（串行会被 close 截断）
        .prop("onSuccess", json!([dismiss()]))
}

/// 编辑：监听地址、方式与启停都在同一张卡里（一行一条）
///
/// 走 `api` 模式：`PATCH /api/endpoints/{id}` 只认 `listen` / `methods` / `enabled`，
/// `initialValues: ${record}` 多带的 `id` / `status` 之类会被服务端忽略。
fn edit_action(ctx: &UiCtx) -> Value {
    persistent(drawer(
        "编辑接入点",
        json!({ "record": "${record}" }),
        vec![
            Node::new("form")
                // 行作用域里的 record 当初始值：走节点级 `data`——内核 Form 对
                // `initialValues` 做**原始值**的 `typeof == 'object'` 检查，字符串表达式会被跳过
                .data(json!("${record}"))
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/endpoints/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存，监听已重建")
                .prop(
                    "errorMessage",
                    "保存失败：监听地址非法，或启用状态下没有可用的接入方式",
                )
                .body([
                    half(
                        Node::new("input-text")
                            .prop("name", "listen")
                            .prop("label", "监听地址")
                            .prop("required", true)
                            .prop("hint", "改动会重建监听，并断开该端口上的在线会话（客户端会自动重连到其余接入点）"),
                    ),
                    methods_field().prop("span", 2),
                    half(
                        Node::new("switch")
                            .prop("name", "enabled")
                            .prop("label", "启用（关闭则停止监听）")
                            .prop("color", "primary"),
                    ),
                ])
                .prop("onSuccess", json!([dismiss()])),
        ],
        footer_cancel_save("保存"),
    ))
}

/// 接入方式多选：选项固定（协议名是代码里的事实），空白由服务端填安全默认
fn methods_field() -> Node {
    Node::new("select")
        .prop("name", "methods")
        .prop("label", "接入方式")
        .prop("multiple", true)
        .prop("chips", true)
        .prop("closableChips", true)
        .data_items(json!([
            { "label": "WSS（TLS 上的 WebSocket）", "value": "wss" },
            { "label": "TLS（裸 TLS，开销最小）", "value": "tls" },
            { "label": "HTTP 升级", "value": "httpupgrade" },
            { "label": "QUIC", "value": "quic" },
            { "label": "明文 WS", "value": "ws" },
            { "label": "明文 TCP", "value": "tcp" },
        ]))
        .prop(
            "hint",
            "新建时留空 = 按安全默认勾选 wss / httpupgrade / quic；裸 tls 与明文方式需显式勾选",
        )
}

/// 手动重载监听：DB 被 CLI 改过、或上次重载有失败项时用
fn reload_button(ctx: &UiCtx) -> Node {
    chain_button(
        "重载监听",
        json!([
            {
                "type": "request",
                "props": {
                    "api": { "method": "POST", "url": ctx.url("/api/endpoints/reload") },
                    // 重载可能部分失败：成功提示只说「已重建」，具体看状态列
                    "messages": {
                        "success": "已按当前配置重建监听，失败项会在状态列显示「未监听」",
                    },
                },
            },
            { "type": "refreshPage" },
        ]),
    )
    .prop("variant", "outlined")
    // 图标必须在 vendor 的图标子集里（`budding-icons.css` 只带了 83 个字形）
    .prop("prependIcon", "mdi-cached")
}

/// 换服务器级握手路径：会让已发出的接入码失效，必须确认
fn rotate_path_button(ctx: &UiCtx) -> Node {
    chain_button(
        "换握手路径",
        json!([
            confirm(
                "换一条服务器级握手路径？",
                "路径是用来伪装流量的。换掉之后，所有已发出的接入码立即失效，客户端需要重新接入。",
                "换路径",
                "warning",
            ),
            {
                "type": "request",
                "props": {
                    "api": { "method": "POST", "url": ctx.url("/api/endpoints/rotate-path") },
                    "messages": {
                        "success": "握手路径已更新，请重新生成接入码（旧码已失效）",
                    },
                },
            },
            { "type": "refreshPage" },
        ]),
    )
    .prop("variant", "text")
    .prop("prependIcon", "mdi-lock-outline")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    fn table_node(schema: &Value) -> &Value {
        &schema["body"][0]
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

    /// 新增按钮：表格工具栏里文案为「新增接入点」的那个（前面只有「刷新」）
    fn create_button(schema: &Value) -> &Value {
        table_node(schema)["content"]["toolbar"]
            .as_array()
            .expect("表格有工具栏")
            .iter()
            .find(|node| node["props"]["text"] == "新增接入点")
            .expect("工具栏里有「新增接入点」")
    }

    fn create_form(schema: &Value) -> Value {
        chain(create_button(schema))[0]["content"]["body"][0].clone()
    }

    #[test]
    fn create_is_a_dialog_and_posts_name_listen_and_methods() {
        let schema = schema();
        let button = create_button(&schema);
        assert_eq!(button["props"]["text"], "新增接入点");
        let open = chain(button);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["type"], "dialog");
        let form = create_form(&schema);
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["api"]["method"], "POST");
        assert_eq!(form["props"]["api"]["url"], "/api/endpoints");
        // 成功后关弹窗 + 刷新必须并发（串行会被 close 截断）
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
        let names: Vec<&str> = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["props"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["name", "listen"]);
        // 方式多选在包装层里：直接放在 grid 里只有半列宽
        let methods = &form["body"][2]["body"][0];
        assert_eq!(methods["props"]["name"], "methods");
        assert_eq!(methods["props"]["multiple"], true);
        // 选项是静态数组（协议名是代码里的事实），不是接口地址
        assert!(methods["data"]["items"].is_array());
    }

    #[test]
    fn edit_sends_only_the_three_patchable_fields() {
        let buttons = row_buttons(&schema());
        let edit = &chain(&buttons[0])[0];
        assert_eq!(edit["type"], "drawer");
        let form = &edit["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/endpoints/${record.id}");
        // 初值走节点级 data（内核 Form 的 initialValues 不接受字符串表达式）
        assert_eq!(form["data"], "${record}");
        assert!(form["props"].get("initialValues").is_none());
        let names: Vec<&str> = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["props"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["listen", "methods", "enabled"]);
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
        // 保存 / 取消放图层页脚（表单内不再有 actions 插槽）
        assert!(form["content"].get("actions").is_none());
        let footer = edit["content"]["footer"].as_array().unwrap();
        assert_eq!(footer.len(), 2);
        assert_eq!(footer[0]["props"]["text"], "取消");
        assert_eq!(footer[0]["action"]["type"], "close");
        assert_eq!(footer[1]["props"]["text"], "保存");
        assert_eq!(footer[1]["action"]["type"], "submit");
    }

    #[test]
    fn row_actions_toggle_without_resending_the_whole_row() {
        let buttons = row_buttons(&schema());
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["编辑", "停用", "启用", "删除"]);
        // 停用只发 enabled：监听地址与方式沿用库里的值（PATCH 语义）
        let disable = chain(&buttons[1]);
        assert_eq!(disable[0]["type"], "confirm");
        assert_eq!(
            disable[1]["props"]["api"]["data"],
            json!({ "enabled": false })
        );
        assert_eq!(
            disable[1]["props"]["api"]["url"],
            "/api/endpoints/${record.id}"
        );
        assert_eq!(buttons[2]["visibleOn"], "${!record.enabled}");
        let delete = chain(&buttons[3]);
        assert_eq!(delete[1]["props"]["api"]["method"], "DELETE");
        assert_eq!(delete[2]["type"], "refreshPage");
    }

    #[test]
    fn rotate_path_is_confirmed_because_invites_die() {
        let schema = schema();
        // 页级动作不再挂 `page.content.actions`（会多占一整行），并入表格工具栏同一行
        assert!(
            schema["content"].get("actions").is_none(),
            "页头不再有动作行"
        );
        let toolbar = table_node(&schema)["content"]["toolbar"]
            .as_array()
            .expect("表格有工具栏");
        let button = |text: &str| {
            toolbar
                .iter()
                .find(|node| node["props"]["text"] == text)
                .unwrap_or_else(|| panic!("工具栏里缺少「{text}」"))
        };
        // 重载：直接请求 + 刷新，不需要确认
        let reload = button("重载监听");
        assert_eq!(chain(reload)[0]["type"], "request");
        assert_eq!(
            chain(reload)[0]["props"]["api"]["url"],
            "/api/endpoints/reload"
        );
        // 换握手路径会让旧接入码失效，必须先确认
        let rotate = button("换握手路径");
        assert_eq!(chain(rotate)[0]["type"], "confirm");
        assert_eq!(
            chain(rotate)[1]["props"]["api"]["url"],
            "/api/endpoints/rotate-path"
        );
    }

    /// 列表筛选在表头弹窗里；工具栏一行 = 刷新 + 重载监听 + 换握手路径 + 新增；页面不自刷新
    #[test]
    fn list_filters_live_in_header_popups_with_a_toolbar() {
        let schema = schema();
        let table = table_node(&schema);
        assert_eq!(table["type"], "query-table");
        assert!(
            table["props"].get("fillHeight").is_none(),
            "不要显式关掉 fillHeight"
        );
        assert!(
            table["content"].get("filter").is_none(),
            "表格上方不再有筛选条"
        );
        assert!(
            schema["source"].get("autoRefresh").is_none(),
            "列表不自刷新"
        );
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        // 工具栏只有一行：刷新 + 重载监听 + 换握手路径 + 新增（不再放统计摘要）
        assert_eq!(
            toolbar.len(),
            4,
            "工具栏 = 刷新 + 重载监听 + 换握手路径 + 新增"
        );
        let labels: Vec<&str> = toolbar
            .iter()
            .map(|node| node["props"]["text"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(labels, vec!["刷新", "重载监听", "换握手路径", "新增接入点"]);
        assert_eq!(toolbar[0]["action"]["type"], "refreshPage");
        assert_eq!(toolbar[3]["props"]["text"], "新增接入点");
        let columns = table["props"]["columns"].as_array().unwrap();
        let by_key = |key: &str| columns.iter().find(|c| c["key"] == key).unwrap();
        assert_eq!(by_key("status")["filterable"], true);
        assert_eq!(
            by_key("listen")["searchable"]["body"][0]["props"]["name"],
            "listen"
        );
    }
}
