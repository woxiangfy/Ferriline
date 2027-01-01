//! 隧道页：公网端口、目标与来源限制，含增删改。
//!
//! 列覆盖归属、公网地址、目标、状态与失败原因、流量与会话、来源限制摘要；写操作走同一套
//! REST（`POST /api/tunnels`、`PATCH|DELETE /api/tunnels/{id}`），不新增接口。
//!
//! **新建与编辑分开**：新建要选客户端与类型，编辑不能改类型与 SNI 主机名（域名隧道的
//! `protocol` 可改，只影响路由过滤）。两张表单各自成卡，而不是硬塞进一张再靠 `disabledOn` 打补丁。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chip, clip, clip_mono, clip_muted, clip_muted_if, close, confirm, country_options,
    create_button, dialog_w, dismiss, dismiss_layers, drawer_w, footer_cancel_save, half, mono,
    muted_if, persistent, property, query_table, refresh_button, reload_button, row_actions,
    row_button, search_field, search_panel, stack, stack_w, status, tile_actions, tile_button,
};

/// 「最近连接」抽屉里的表格节点 id（工具栏刷新与后续扩展用 `invoke reload` 寻址）
const CONNECTIONS_TABLE_ID: &str = "tunnels-connections-table";

/// 隧道归属副行：客户端名（本地归属显示「服务端自身」）；域名隧道的域名由
/// 「公网地址 / 目标」列的公网地址承载，这里不再拼 SNI（长域名会被截断）
const TUNNEL_SUB_EXPR: &str =
    "${record.client_kind === 'local' ? '服务端自身' : (record.client_name || '-')}";
/// 流量列：入 / 出（内置 `bytes` 过滤器，IEC 单位）
const TRAFFIC_PAIR_EXPR: &str =
    "${FILTER(record.stats?.bytes_in, 'bytes') + ' / ' + FILTER(record.stats?.bytes_out, 'bytes')}";
/// 状态列副行：已禁用 / 目标健康 / 最后一次错误（unknown 是默认态，不占一行噪音）
const TUNNEL_HINT_EXPR: &str = "${CONCAT_WS(' · ', !record.enabled ? '已禁用' : '', record.stats?.health === 'up' ? '目标 可达' : '', record.stats?.health === 'down' ? '目标 不可达' : '', record.last_error || '')}";
/// 丢弃原因映射（写入页面节点数据域 `DROP_LABELS`，供 `OBJECT_JOIN` 引用）
fn drop_labels() -> Value {
    json!({
        "rate_limit": "触发限速",
        "acl": "来源规则",
        "geo": "国家规则",
        "target_down": "目标不可用",
        "table_full": "会话表满",
        "queue_full": "队列满",
        "offline": "客户端离线",
        "quota": "并发配额",
        "oversize": "包超大",
        "open_stream": "开流失败"
    })
}
/// 状态映射：表格「状态」列与管理抽屉「状态」字段共用一份文案与颜色
fn state_status() -> Value {
    json!({
        "running": { "text": "运行中", "color": "success" },
        "stopped": { "text": "已停止", "color": "secondary" },
        "error": { "text": "错误", "color": "error" },
        "disabled": { "text": "已禁用", "color": "warning" }
    })
}
/// 丢弃汇总：按原因映射中文并用 ` · ` 拼接（`OBJECT_JOIN` 保持对象键的插入顺序）
const DROP_SUMMARY_EXPR: &str = "${OBJECT_JOIN(record.stats?.dropped_by_reason, DROP_LABELS)}";
const DROP_SUMMARY_OR_DASH: &str =
    "${OBJECT_JOIN(record.stats?.dropped_by_reason, DROP_LABELS) || '-'}";
/// 单类名单的「标签 N 条」片段：名单非空时显示条数（`SPLIT` 去空白、去空项）。
/// 表达式内核没有局部变量，条数在条件与文案里各写一次——两处共用同一表达式
fn policy_count_expr(field: &str, label: &str) -> String {
    format!(
        "LEN(SPLIT(record.{field}, ',', true)) ? '{label} ' + LEN(SPLIT(record.{field}, ',', true)) + ' 条' : ''"
    )
}

/// 来源限制列摘要：只数四类名单的条数，全空时显示「不限」
fn policy_brief_expr() -> String {
    format!(
        "${{CONCAT_WS(' · ', {}, {}, {}, {}) || '不限'}}",
        policy_count_expr("allow_cidrs", "IP白名单"),
        policy_count_expr("deny_cidrs", "IP黑名单"),
        policy_count_expr("allow_countries", "国家白名单"),
        policy_count_expr("deny_countries", "国家黑名单"),
    )
}
/// 「管理」抽屉限额摘要：限速 / 并发 / PROXY（0 或 none 不显示），全空显示 `-`
const TUNNEL_LIMITS_EXPR: &str = "${CONCAT_WS(' · ', record.rate_kbps ? '限速 ' + record.rate_kbps + ' KB/s' : '', record.max_conns ? '并发上限 ' + record.max_conns : '', record.proxy_proto && record.proxy_proto !== 'none' ? 'PROXY ' + record.proxy_proto : '') || '-'}";
/// 连接列：活动 / 总连接（如 `9 / 1905`）；有丢弃时追加丢弃条数
const CONN_SUMMARY_EXPR: &str = "${(record.stats?.active_streams || 0) + ' / ' + (record.stats?.total_streams || 0) + (record.stats?.dropped ? ' · 丢弃 ' + record.stats.dropped : '')}";
/// 定时摘要的「N 条（· 启用 M）」头部片段：定时列首行与管理抽屉摘要共用一份
fn schedule_count_expr() -> String {
    "record.schedule_count + ' 条' + ((record.schedule_enabled || 0) < record.schedule_count ? ' · 启用 ' + (record.schedule_enabled || 0) : '')"
        .to_string()
}

/// 下次动作的中文三元链（on / off / toggle → 开 / 关 / 翻转，未知值原样兜底）：
/// 定时列与管理抽屉摘要共用一份，新增动作枚举只改这里
fn schedule_action_label_expr() -> String {
    "(record.schedule_next_action === 'on' ? '开' : record.schedule_next_action === 'off' ? '关' : record.schedule_next_action === 'toggle' ? '翻转' : (record.schedule_next_action || '-'))"
        .to_string()
}

/// 定时列第一行：`2 条` 或 `2 条 · 启用 1`；无规则显示 `-`
fn schedule_head_expr() -> String {
    format!(
        "${{record.schedule_count ? {} : '-'}}",
        schedule_count_expr()
    )
}

/// 定时列第二行：未全局暂停且有下次时间时的紧凑文案（管理抽屉用完整时间）
fn schedule_next_expr() -> String {
    format!(
        "${{!record.schedule_paused && record.schedule_count && record.schedule_next_at ? '下次 ' + DATE_FORMAT(record.schedule_next_at, 'MM-DD HH:mm') + ' ' + {} : ''}}",
        schedule_action_label_expr()
    )
}

/// 管理抽屉「定时」单行摘要：条数 + 启用 + 全局暂停 / 下次执行（完整时间）
fn schedule_summary_expr() -> String {
    format!(
        "${{record.schedule_count ? {} + (record.schedule_paused ? ' · 全局暂停' : (record.schedule_next_at ? ' · 下次 ' + DATE_FORMAT(record.schedule_next_at, 'YYYY/MM/DD HH:mm:ss') + ' ' + {} : '')) : '-'}}",
        schedule_count_expr(),
        schedule_action_label_expr()
    )
}

pub fn schema(ctx: &UiCtx) -> Value {
    // 摘要表达式各绑定一次：来源限制列的 tooltip 与正文共用同一份
    let policy_brief = policy_brief_expr();
    let schedule_head = schedule_head_expr();
    let schedule_next = schedule_next_expr();
    let columns = json!([
        {
            "key": "name",
            "label": "隧道",
            "width": 176,
            // 表头放大镜：隧道名 + 归属客户端（字段必须是行字段，不能写 keywords）
            "searchable": search_panel(vec![
                search_field("name", "隧道名包含"),
                search_field("client_name", "归属客户端包含"),
            ]),
            "body": stack_w(vec![
                clip("${record.name}", 160),
                clip_muted(TUNNEL_SUB_EXPR, 160),
            ], 160),
        },
        {
            "key": "kind",
            "label": "协议",
            "width": 72,
            // 表头漏斗按去重值多选；mapping 同时给选项文案
            "filterable": true,
            "mapping": { "tcp": "TCP", "udp": "UDP", "sni": "域名" },
        },
        {
            "key": "public_addr",
            "label": "公网地址 / 目标",
            "width": 176,
            // 表头放大镜：公网地址与目标各一个包含匹配
            "searchable": search_panel(vec![
                search_field("public_addr", "公网地址包含"),
                search_field("target", "目标包含"),
            ]),
            // 上下结构：上行公网地址、下行内网目标（合并成一列）
            "body": stack_w(vec![
                clip_mono("${record.public_addr}", 160),
                clip_mono("${record.target}", 160),
            ], 160),
        },
        {
            "key": "state",
            "label": "状态",
            "width": 110,
            "filterable": true,
            "mapping": { "running": "运行中", "stopped": "已停止", "error": "错误", "disabled": "已禁用" },
            "body": stack_w(vec![
                status("${record.state}", state_status()),
                clip_muted_if(TUNNEL_HINT_EXPR, 96, TUNNEL_HINT_EXPR),
            ], 96),
        },
        {
            "key": "stats",
            "label": "流量 / 连接",
            "width": 150,
            "body": stack_w(vec![
                clip(TRAFFIC_PAIR_EXPR, 134),
                clip_muted(CONN_SUMMARY_EXPR, 134),
                clip_muted_if(DROP_SUMMARY_EXPR, 134, DROP_SUMMARY_EXPR),
            ], 134),
        },
        {
            "key": "policy",
            "label": "来源限制",
            "width": 210,
            // 摘要（几条规则）贴左、铅笔图标贴右；单元格只收一个节点，用横向 flex 排
            "body": cell_with_edit(
                // 规则摘要常常比列宽长：截断 + 悬停看全文
                Node::new("tooltip")
                    .prop("text", policy_brief.clone())
                    .prop("maxWidth", 360)
                    .content(
                        "body",
                        [Node::from(clip(&policy_brief, 140))],
                    )
                    .build(),
                policy_action(ctx),
                "tunnels-policy-edit",
                "修改来源限制",
            ),
        },
        {
            "key": "schedule",
            "label": "定时",
            // 两行：第一行条数，第二行下次执行（紧凑时间）或「全局暂停」；列宽按最长一行留足，
            // 避免完整时间被截成「下次 202…」
            "width": 230,
            "body": cell_with_edit(
                stack_w(vec![
                    clip_muted(&schedule_head, 172),
                    // 全局暂停优先展示：暂停期间 next_run_at 仍会被滚动到未来，只显示
                    // 「下次…」会让人误以为规则会到点执行
                    text("全局暂停")
                        .prop("size", "small")
                        .prop("color", "warning")
                        .style(json!({ "maxWidth": "172px" }))
                        .visible_on("${record.schedule_paused && record.schedule_count}")
                        .build(),
                    text(&schedule_next)
                        .prop("size", "small")
                        .prop("truncate", true)
                        .style(json!({ "maxWidth": "172px", "opacity": 0.7 }))
                        .visible_on("${!record.schedule_paused && record.schedule_count && record.schedule_next_at}")
                        .build(),
                ], 172),
                super::tunnel_schedules::drawer_action(ctx),
                "tunnels-schedule-edit",
                "修改定时规则",
            ),
        },
    ]);

    Node::new("page")
        .data(json!({ "DROP_LABELS": drop_labels() }))
        .source(ctx.url("/api/tunnels"))
        // 不套 card、不写表格 title：页面标题由顶栏路由 meta 承担，工具栏只留刷新与新建
        .body([query_table(
            columns,
            Some("还没有隧道"),
            vec![
                refresh_button(),
                create_button("新建隧道", create_dialog(ctx), "tunnels-create"),
            ],
        )
        .data_exp_items("${items}")
        .prop("rowKey", "id")
        .content("rowActions", [row_actions_cell(ctx)])
        .test_id("tunnels-table")])
        // 新建在表格工具栏里：页头只留页面级动作
        .build()
}

/// 行操作：连接记录 / 管理
///
/// 「定时」与「来源限制」的修改入口在各列摘要旁，行内按钮只保留两个。
fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        row_button("连接", json!([connections_action(ctx)])),
        row_button("管理", json!([manage_action(ctx)])),
    ])
}

/// 单元格右侧的铅笔图标按钮（摘要旁直接给入口，图标不占文字宽度）
///
/// 表格列的 `body` 只收一个节点，摘要 + 按钮用横向 flex 排；按钮是图标按钮
/// （`text` 只作 `aria-label`，不显示文案），悬停 tooltip 说明具体动作。
/// `action` 是动作对象（抽屉），按钮的动作链里只有它一步。
fn cell_with_edit(body: Value, action: Value, test_id: &str, tip: &str) -> Value {
    let button = row_button("修改", json!([action]))
        .prop("icon", "mdi-pencil")
        .test_id(test_id);
    let edit = Node::new("tooltip")
        .prop("text", tip)
        .prop("location", "top")
        .content("body", [button])
        .build();
    Node::new("flex")
        .prop("gap", 4)
        .prop("align", "center")
        // 摘要超宽时截断（clip 的 maxWidth），按钮保持在同一行（rowActions 同款）
        .prop("wrap", false)
        // 单元格里的 Flex 默认带 `mb-4`（16px），会把内容整体上顶、行高变大；
        // 用 1.9.5 的 `noMargin` 关掉
        .prop("noMargin", true)
        .body([Node::from(body), Node::from(edit)])
        .build()
}

/// 「管理」抽屉：键值表（这条隧道是什么）+ 一排操作按钮（能对它做什么）
///
/// 停用是「保留配置、停止监听」，删除是「释放端口、连接中断」，两件事的误点成本差一个量级，
/// 所以停用也要二次确认，但文案写明「配置保留、可再启用」。
fn manage_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "管理隧道",
        520,
        json!({ "record": "${record}", "DROP_LABELS": drop_labels() }),
        vec![
            property(json!([
                { "key": "id", "label": "ID", "content": "${'#' + record.id}", "copyable": true },
                {
                    "key": "kind",
                    "label": "协议",
                    "content": "${record.kind === 'sni' ? '域名' : (record.kind === 'udp' ? 'UDP' : 'TCP')}"
                },
                {
                    "key": "state",
                    "label": "状态",
                    "content": status("${record.state}", state_status())
                },
                { "key": "public", "label": "公网地址", "content": "${record.public_addr}", "copyable": true },
                { "key": "target", "label": "目标", "content": "${record.target}", "copyable": true },
                { "key": "client", "label": "客户端", "content": TUNNEL_SUB_EXPR, "span": 2 },
                { "key": "traffic", "label": "流量", "content": TRAFFIC_PAIR_EXPR },
                { "key": "conns", "label": "连接（活动 / 总数）", "content": CONN_SUMMARY_EXPR },
                { "key": "drops", "label": "丢弃", "content": DROP_SUMMARY_OR_DASH, "span": 2 },
                { "key": "policy", "label": "来源限制", "content": policy_brief_expr(), "span": 2 },
                { "key": "limits", "label": "限额", "content": TUNNEL_LIMITS_EXPR, "span": 2 },
                { "key": "schedule", "label": "定时", "content": schedule_summary_expr(), "span": 2 },
                { "key": "error", "label": "最近错误", "content": "${record.last_error || '-'}", "span": 2 },
            ])),
            Node::new("divider"),
            Node::new("text")
                .prop("text", "操作")
                .prop("size", "small")
                .prop("color", "secondary"),
            tile_actions(vec![
                tile_button("编辑", json!([edit_action(ctx)])),
                tile_button(
                    "复制地址",
                    json!([{
                        "type": "copy",
                        "props": { "text": "${record.public_addr}", "message": "公网地址已复制" },
                    }]),
                ),
                // 定时规则由行内「定时」按钮维护，管理抽屉里不重复
                tile_button("停用", disable_chain(ctx)).visible_on("${record.enabled}"),
                tile_button("启用", enable_chain(ctx)).visible_on("${!record.enabled}"),
                tile_button("删除", delete_chain(ctx)).prop("color", "error"),
            ]),
        ],
        vec![],
    )
}

fn disable_chain(ctx: &UiCtx) -> Value {
    json!([
        confirm(
            "停用这条隧道？",
            "公网端口会停止监听，正在转发的连接立即中断；配置保留，重新启用即恢复。",
            "停用",
            "warning",
        ),
        {
            "type": "request",
            "props": {
                "api": {
                    "method": "PATCH",
                    "url": ctx.url("/api/tunnels/${record.id}"),
                    "data": { "enabled": false },
                },
                "messages": { "success": "已停用" },
            },
        },
        dismiss(),
    ])
}

fn enable_chain(ctx: &UiCtx) -> Value {
    json!([
        {
            "type": "request",
            "props": {
                "api": {
                    "method": "PATCH",
                    "url": ctx.url("/api/tunnels/${record.id}"),
                    "data": { "enabled": true },
                },
                "messages": { "success": "已启用" },
            },
        },
        dismiss(),
    ])
}

fn delete_chain(ctx: &UiCtx) -> Value {
    json!([
        confirm(
            "删除这条隧道？",
            "公网端口立即释放，正在转发的连接会中断；此操作不可撤销。",
            "删除",
            "error",
        ),
        {
            "type": "request",
            "props": {
                "api": { "method": "DELETE", "url": ctx.url("/api/tunnels/${record.id}") },
                "messages": { "success": "已删除" },
            },
        },
        dismiss(),
    ])
}

/// 新建弹窗：表单成功后 `dismiss()` 关弹窗并刷新
///
/// 客户端下拉的选项直接取 `/api/clients`（`items` 支持「选项数组或接口地址」两种写法，
/// 表达式不在其中），字段名 `name` / `id` 用 `itemTitle` / `itemValue` 指过去。
fn create_dialog(ctx: &UiCtx) -> Value {
    // 两列网格 + 常显说明：520 宽时每列只有 240px，说明一律折两行、字段挤成一团
    dialog_w("新建隧道", 720, json!({}), vec![create_form(ctx)], vec![])
}

/// 新建表单：公网端口留空自动分配；SNI 在同一张表单里
///
/// 新建只保留必填项与 PROXY 协议：限速 / 并发上限隐藏（后端缺省 0 = 不限）、
/// 来源 IP / 国家限制与拒绝入表也不出现，要配置时走「来源限制」列与「管理」
/// 抽屉里的编辑入口。
fn create_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        .prop("layout", "grid")
        .prop("columns", 2)
        .prop("actionsAlign", "end")
        .prop(
            "api",
            json!({ "method": "POST", "url": ctx.url("/api/tunnels") }),
        )
        .prop("successMessage", "隧道已创建")
        // 不写静态 errorMessage：默认请求会把服务端 4xx 的 {message} 透成
        // Error.message，表单缺省分支直接展示真实原因（端口越界 / 重名 / 目标冲突等）
        .body(
            [
                vec![half(client_field(ctx))],
                vec![
                    half(
                        Node::new("input-text")
                            .prop("name", "name")
                            .prop("label", "隧道名称")
                            .prop("required", true)
                            .prop("maxlength", 64)
                            .prop("counter", 64)
                            .prop("placeholder", "例如：ssh"),
                    ),
                    kind_field(),
                ],
                target_fields(),
                vec![public_port_field(), sni_host_field(), protocol_field(true)],
                // 限速 / 并发上限按默认 0（不限）创建：新建要填的内容最小化
                vec![proxy_proto_field()],
            ]
            .concat(),
        )
        .content(
            "actions",
            [
                Node::new("button")
                    .prop("text", "创建")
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

/// 编辑：右侧抽屉，带出原值
///
/// 类型与 SNI 主机名不可改（`PATCH /api/tunnels/{id}` 不接受，改它们要重建隧道）；
/// 域名隧道的 `protocol` 可改（D5-B：只影响路由条目的协议过滤，不重建监听）。
/// 来源 IP / 国家规则与拒绝入表不在这里改：由「来源限制」列的修改按钮维护，
/// 编辑抽屉只管这条隧道本身；启停也不在表单里（「管理」抽屉已有停用 / 启用
/// 按钮，不重复）。保存 / 取消落在图层页脚。
fn edit_action(ctx: &UiCtx) -> Value {
    persistent(drawer_w(
        "编辑隧道",
        600,
        json!({ "record": "${record}" }),
        vec![
            Node::new("form")
                .prop("layout", "grid")
                .prop("columns", 2)
                // 行作用域里的 record 当初始值：`data` 写成**字符串表达式**（内核 Form
                // 只对 `data` 整体求值一次，对象里的 `${}` 不会逐项求值）
                .data(json!("${record}"))
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/tunnels/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存")
                .body(
                    [
                        vec![
                            half(
                                Node::new("input-text")
                                    .prop("name", "name")
                                    .prop("label", "名称")
                                    .prop("required", true)
                                    .prop("maxlength", 64),
                            ),
                            public_port_field(),
                        ],
                        target_fields(),
                        vec![sni_readonly_field(), protocol_field(false)],
                        limit_fields(),
                    ]
                    .concat(),
                )
                // 本抽屉叠在「管理」抽屉上面：保存后两层一起关（多关一层无害）
                .prop("onSuccess", json!([dismiss_layers(2)])),
        ],
        footer_cancel_save("保存"),
    ))
}

/// 「来源限制」列的修改抽屉：来源 IP 三态 + 国家三态 + 拒绝入表
///
/// 与编辑抽屉同用一张 `PATCH /api/tunnels/{id}`（`submitData` 只覆盖四列折算 + 常规
/// 字段照常提交），行为与旧表单完全一致，只是入口从「管理 → 编辑」挪到列表列里。
/// 初值三件套沿用 18 册 §9 的结论：`data` 整块 `${record}` + `dataExp` 派生三态键。
/// 表单项整行竖向排布（不做两列栅格：初始只显示 IP 三态 / 国家三态 / 拒绝入表
/// 三项，两列会把第三项挤成半宽孤行）；保存 / 取消放图层页脚。
fn policy_action(ctx: &UiCtx) -> Value {
    persistent(drawer_w(
        "来源限制",
        600,
        json!({ "record": "${record}" }),
        vec![
            Node::new("form")
                .data(json!("${record}"))
                .data_exp(rule_initial_rules())
                .prop("submitData", rule_submit_data())
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/tunnels/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存")
                .body([rule_fields(), denied_fields()].concat())
                // 独立抽屉（不叠层）：关一层 + 刷新
                .prop("onSuccess", json!([dismiss()])),
        ],
        footer_cancel_save("保存"),
    ))
}

/// 最近连接：单隧道视图的抽屉（15 册 §5.3）
///
/// 请求带 `tunnel_id`（服务端下推给 SQL）、**不带 `stage`**——单隧道视图要同时看到
/// 正常与拒绝，拒绝行由 `result` 三档标签区分，完整原因在结果的副行里。
/// 表格不套 card（多一圈边框）：`query-table` 直接做抽屉正文，`fillHeight` 内核默认
/// 开着，表头表尾固定、只滚中间。
fn connections_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "最近连接",
        720,
        json!({ "record": "${record}" }),
        vec![
            connections_table()
                // 全站不自刷新：source 挂表格自身，手动刷新走节点 `id` 的 `reload` 指令
                .source(ctx.url("/api/logs/connections?tunnel_id=${record.id}&limit=200")),
        ],
        vec![],
    )
}

fn connections_table() -> Node {
    let columns = json!([
        {
            "key": "started_at",
            "label": "时间",
            "width": 110,
            "body": text("${record.started_at | ago}").build(),
        },
        {
            "key": "remote",
            "label": "来源",
            "body": mono("${record.remote}"),
        },
        {
            "key": "bytes_in",
            "label": "入",
            "width": 90,
            "align": "end",
            "body": text("${record.bytes_in | bytes}").build(),
        },
        {
            "key": "bytes_out",
            "label": "出",
            "width": 90,
            "align": "end",
            "body": text("${record.bytes_out | bytes}").build(),
        },
        {
            "key": "result",
            "label": "结果",
            "width": 220,
            "body": stack(vec![
                chip(
                    "${record.result === 'error' ? '失败' : record.result === 'denied' ? '拒绝' : '正常'}",
                    "${record.result === 'error' ? 'error' : record.result === 'denied' ? 'warning' : 'success'}",
                ),
                // 拒绝与失败的完整原因（被哪条规则拒、目标为什么断）放副行
                muted_if("${record.error || ''}", "${record.error}"),
            ]),
        },
    ]);
    // source 在「连接」抽屉里挂到本表格节点上；同节点不写 `items`——
    // 1.9.5 契约：source 存在时 items 被忽略（SOURCE_ITEMS_IGNORED）
    query_table(
        columns,
        Some("还没有连接记录"),
        vec![reload_button(CONNECTIONS_TABLE_ID)],
    )
    .id(CONNECTIONS_TABLE_ID)
    .prop("density", "compact")
}

/// 客户端下拉：只管「挂在哪台客户端下」，本地归属就是服务端自身
/// （域名隧道线格式仍是 TCP，受客户端策略 allowed_kinds 的 tcp 约束；勾 SNI 不放行）
fn client_field(ctx: &UiCtx) -> Node {
    Node::new("select")
        .prop("name", "client_id")
        .prop("label", "客户端")
        .prop("required", true)
        // 选项来自接口（响应取 items），itemTitle / itemValue 指到客户端字段上
        .source(ctx.url("/api/clients"))
        .prop("itemTitle", "name")
        .prop("itemValue", "id")
        .prop("hint", "隧道必须挂在客户端下：流量由它送到内网目标")
}

fn kind_field() -> Node {
    half(
        Node::new("select")
            .prop("name", "kind")
            .prop("label", "类型")
            .prop("required", true)
            .prop("defaultValue", "tcp")
            .data_items(json!([
                { "label": "TCP", "value": "tcp" },
                { "label": "UDP", "value": "udp" },
                { "label": "域名（HTTP / HTTPS）", "value": "sni" },
            ]))
            .prop("hint", "创建后不可修改，需要换类型请重建隧道"),
    )
}

fn target_fields() -> Vec<Node> {
    vec![
        half(
            Node::new("input-text")
                .prop("name", "target_host")
                .prop("label", "内网地址")
                .prop("required", true)
                .prop("placeholder", "127.0.0.1")
                .prop("hint", "客户端所在网络里能连到的地址"),
        ),
        half(
            Node::new("number")
                .prop("name", "target_port")
                .prop("label", "内网端口")
                .prop("required", true)
                .prop("min", 1)
                .prop("max", 65535)
                .prop("placeholder", "22"),
        ),
    ]
}

fn public_port_field() -> Node {
    half(
        Node::new("number")
            .prop("name", "public_port")
            .prop("label", "公网端口")
            .prop("min", 1)
            .prop("max", 65535)
            .prop("placeholder", "留空自动分配")
            // 区间以设置页为准，这里只给默认值提醒（写死 42782 这类区间外端口是常见失败）
            .prop(
                "hint",
                format!(
                    "改动会重建监听，在线连接会中断；须在端口区间内（默认 {}–{}，见「设置」）",
                    crate::allocator::DEFAULT_RANGE_START,
                    crate::allocator::DEFAULT_RANGE_END
                ),
            ),
    )
}

/// 域名：只有新建时能填，编辑时只读展示
///
/// 新建表单里按类型出现（`visibleOn`），编辑表单里恒显为只读——改不了的值也要让人看见，
/// 否则「这条隧道为什么只对某个域名生效」就无从查起。
fn sni_host_field() -> Node {
    half(
        Node::new("input-text")
            .prop("name", "sni_host")
            .prop("label", "域名")
            .prop("placeholder", "wiki.example.com")
            .prop("hint", "HTTPS 取 SNI、HTTP 取 Host，仅域名隧道使用")
            // 表单字段的 visibleOn 走**平铺数据域**（同页 ip_mode / country_mode 一致）：
            // 写成 `values.kind` 取不到值，切到域名也不会显示出这个字段（已修）
            .visible_on("${kind === 'sni'}")
            // 只在域名下必填：非域名时这个字段是隐藏的，不能拿 required 卡住提交
            .prop(
                "rules",
                json!({
                    "validator": "${values.kind !== 'sni' || !!value}",
                    "messages": { "validator": "域名隧道必须填域名" },
                }),
            ),
    )
}

/// 域名隧道协议：新建默认「两者都接受」（D2），编辑可改（D5-B）
///
/// `create=true` 时带 `defaultValue=both` 并在新建表单作用域用 `kind` 判显隐；
/// `create=false` 在编辑抽屉里初值来自表单 `data`（`${record}`），按 `record.kind` 判显隐。
fn protocol_field(create: bool) -> Node {
    let mut select = Node::new("select")
        .prop("name", "protocol")
        .prop("label", "协议")
        .data_items(json!([
            { "label": "HTTPS（按 SNI）", "value": "tls" },
            { "label": "HTTP（按 Host）", "value": "http" },
            { "label": "两者都接受", "value": "both" },
        ]))
        .prop("hint", "HTTPS 取 SNI、HTTP 取 Host；创建后可在编辑里修改");
    if create {
        select = select
            .prop("defaultValue", "both")
            .visible_on("${kind === 'sni'}");
    } else {
        select = select.visible_on("${record.kind === 'sni'}");
    }
    half(select)
}

fn sni_readonly_field() -> Node {
    half(
        Node::new("input-text")
            .prop("name", "sni_host")
            .prop("label", "域名")
            .prop("readonly", true)
            .prop("hint", "创建后不可修改，需要变更请重建隧道")
            .visible_on("${record.kind === 'sni'}"),
    )
}

/// 编辑用的限速 / 并发上限 / PROXY 协议（新建不显示前两项，按默认 0 创建）
fn limit_fields() -> Vec<Node> {
    vec![
        half(
            Node::new("number")
                .prop("name", "rate_kbps")
                .prop("label", "限速")
                .prop("min", 0)
                .prop("defaultValue", 0)
                .prop("hint", "KB/s，0 = 不限"),
        ),
        half(
            Node::new("number")
                .prop("name", "max_conns")
                .prop("label", "并发上限")
                .prop("min", 0)
                .prop("defaultValue", 0)
                .prop("hint", "在途连接数，0 = 不限（UDP 用全局会话上限）"),
        ),
        proxy_proto_field(),
    ]
}

fn proxy_proto_field() -> Node {
    half(
        Node::new("select")
            .prop("name", "proxy_proto")
            .prop("label", "PROXY 协议")
            .prop("defaultValue", "none")
            .data_items(json!([
                { "label": "不注入", "value": "none" },
                { "label": "v1（文本）", "value": "v1" },
                { "label": "v2（二进制）", "value": "v2" },
            ]))
            .prop("hint", "目标监听需开启 proxy_protocol（UDP 不支持）"),
    )
}

/// 三态单选项：不启用 / 黑名单 / 白名单（来源 IP 与国家共用一份顺序与文案）
fn mode_items() -> Value {
    json!([
        { "label": "不启用", "value": "none" },
        { "label": "黑名单", "value": "deny" },
        { "label": "白名单", "value": "allow" },
    ])
}

/// 来源 IP / 国家限制：三态（不启用 / 白名单 / 黑名单）+ 输入框
///
/// 后端只认 `allow_cidrs` / `deny_cidrs` / `allow_countries` / `deny_countries` 四列；
/// 三态是 UI 的互斥表达，提交时由 [`rule_submit_data`] 折算成「只写选中的那一列，
/// 另一列显式发空串」——切到「不启用」必须能清空旧名单。
///
/// 国家只给**一个**输入框（自动补全多选，候选是全部 ISO 码），避免两个输入表达同一个值。
fn rule_fields() -> Vec<Node> {
    vec![
        Node::new("radio")
            .prop("name", "ip_mode")
            .prop("label", "来源 IP 限制")
            .prop("inline", true)
            .data_items(mode_items())
            .prop(
                "hint",
                "白名单只放行名单内的来源；黑名单拒绝名单内的来源，其余放行",
            ),
        Node::new("textarea")
            .prop("name", "ip_text")
            .prop(
                "label",
                "${ip_mode === 'deny' ? '拒绝来源 CIDR' : '允许来源 CIDR'}",
            )
            .prop("rows", 2)
            .prop(
                "placeholder",
                "${ip_mode === 'deny' ? '203.0.113.0/24\\n198.51.100.7/32' : '192.168.1.0/24\\n10.0.0.0/8'}",
            )
            .prop("hint", "逗号或换行分隔；留空 = 不限制（等同不启用）")
            .visible_on("${ip_mode !== 'none'}"),
        Node::new("radio")
            .prop("name", "country_mode")
            .prop("label", "国家 / 地区限制")
            .prop("inline", true)
            .data_items(mode_items())
            .prop(
                "hint",
                "需要服务端在 data_dir/geoip/ 放好国家库；全局名单仍然生效，隧道不能放宽全局",
            ),
        Node::new("autocomplete")
            .prop("name", "country_list")
            .prop(
                "label",
                "${country_mode === 'deny' ? '拒绝国家 / 地区' : '允许国家 / 地区'}",
            )
            .prop("multiple", true)
            .prop("chips", true)
            .prop("clearable", true)
            .data_items(country_options())
            .prop(
                "hint",
                "ISO 3166-1 两位码，输入即筛；点选或回车加入，可逐个移除",
            )
            .visible_on("${country_mode !== 'none'}"),
    ]
}

/// 三态编辑 → 后端四列的提交映射（`submitData` 只覆盖这四列，其余照常随表单提交）
///
/// 注意 api 模式的 `submitData` 作用域是**表单值平铺**（`ip_mode` / `ip_text`），
/// 不是事件模式的 `values.xxx`——两种作用域形状不一样，写错会静默提交空串。
fn rule_submit_data() -> Value {
    json!({
        "allow_cidrs": "${ip_mode === 'allow' ? (ip_text || '') : ''}",
        "deny_cidrs": "${ip_mode === 'deny' ? (ip_text || '') : ''}",
        "allow_countries": "${country_mode === 'allow' ? ARRAY_JOIN(country_list, ',') : ''}",
        "deny_countries": "${country_mode === 'deny' ? ARRAY_JOIN(country_list, ',') : ''}",
    })
}

/// 编辑用的三态派生键：按已有 allow / deny 反推模式与名单
///
/// 放在节点级 `dataExp`（按值求值、响应式并入作用域）：表单的 `data` 已经把
/// `record` 整块种子化，这里只补 `ip_mode` / `ip_text` / `country_mode` /
/// `country_list` 四个派生键，字段按「数据域同名标识符」回退取初值。
fn rule_initial_rules() -> Value {
    json!({
        "ip_mode": "${record.allow_cidrs ? 'allow' : (record.deny_cidrs ? 'deny' : 'none')}",
        "ip_text": "${record.allow_cidrs || record.deny_cidrs || ''}",
        "country_mode": "${record.allow_countries ? 'allow' : (record.deny_countries ? 'deny' : 'none')}",
        "country_list": "${record.allow_countries || record.deny_countries ? ARRAY_UNIQ(SPLIT(UPPER(record.allow_countries || record.deny_countries), ',')) : []}",
    })
}

/// 拒绝入表三态（15 册 §5.3）：`-1` 跟随全局 / `1` 总是记录 / `0` 永不记录
///
/// 值是数字（`PATCH /api/tunnels` 按 i64 校验 `-1..=1`）；编辑表单的初值来自
/// `${record.log_denied}`，`/api/tunnels` 已带该字段。缺省「跟随全局」——
/// 升级后行为与开关上线前一致。
fn denied_fields() -> Vec<Node> {
    vec![
        Node::new("select")
            .prop("name", "log_denied")
            .prop("label", "拒绝入表")
            .prop("defaultValue", -1)
            .data_items(json!([
                    { "label": "跟随全局", "value": -1 },
                    { "label": "记录", "value": 1 },
                    { "label": "不记录", "value": 0 },
                ]))
            .prop(
                "hint",
                "把被规则拒绝的连接写入连接日志；全局开关在「设置 · 日志与 UDP」，改动最迟 15s 生效",
            ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 抽出来的表达式函数必须逐字节还原原来的常量：内核按字符串求值，
    /// 多一个空格、少一个括号都只会坏在运行期。本用例钉住产物原文。
    #[test]
    fn extracted_expr_fns_reproduce_the_original_constants() {
        assert_eq!(
            schedule_head_expr(),
            "${record.schedule_count ? record.schedule_count + ' 条' + ((record.schedule_enabled || 0) < record.schedule_count ? ' · 启用 ' + (record.schedule_enabled || 0) : '') : '-'}"
        );
        assert_eq!(
            schedule_next_expr(),
            "${!record.schedule_paused && record.schedule_count && record.schedule_next_at ? '下次 ' + DATE_FORMAT(record.schedule_next_at, 'MM-DD HH:mm') + ' ' + (record.schedule_next_action === 'on' ? '开' : record.schedule_next_action === 'off' ? '关' : record.schedule_next_action === 'toggle' ? '翻转' : (record.schedule_next_action || '-')) : ''}"
        );
        assert_eq!(
            schedule_summary_expr(),
            "${record.schedule_count ? record.schedule_count + ' 条' + ((record.schedule_enabled || 0) < record.schedule_count ? ' · 启用 ' + (record.schedule_enabled || 0) : '') + (record.schedule_paused ? ' · 全局暂停' : (record.schedule_next_at ? ' · 下次 ' + DATE_FORMAT(record.schedule_next_at, 'YYYY/MM/DD HH:mm:ss') + ' ' + (record.schedule_next_action === 'on' ? '开' : record.schedule_next_action === 'off' ? '关' : record.schedule_next_action === 'toggle' ? '翻转' : (record.schedule_next_action || '-')) : '')) : '-'}"
        );
        assert_eq!(
            policy_brief_expr(),
            "${CONCAT_WS(' · ', LEN(SPLIT(record.allow_cidrs, ',', true)) ? 'IP白名单 ' + LEN(SPLIT(record.allow_cidrs, ',', true)) + ' 条' : '', LEN(SPLIT(record.deny_cidrs, ',', true)) ? 'IP黑名单 ' + LEN(SPLIT(record.deny_cidrs, ',', true)) + ' 条' : '', LEN(SPLIT(record.allow_countries, ',', true)) ? '国家白名单 ' + LEN(SPLIT(record.allow_countries, ',', true)) + ' 条' : '', LEN(SPLIT(record.deny_countries, ',', true)) ? '国家黑名单 ' + LEN(SPLIT(record.deny_countries, ',', true)) + ' 条' : '') || '不限'}"
        );
        assert_eq!(
            state_status(),
            json!({
                "running": { "text": "运行中", "color": "success" },
                "stopped": { "text": "已停止", "color": "secondary" },
                "error": { "text": "错误", "color": "error" },
                "disabled": { "text": "已禁用", "color": "warning" }
            })
        );
        assert_eq!(
            mode_items(),
            json!([
                { "label": "不启用", "value": "none" },
                { "label": "黑名单", "value": "deny" },
                { "label": "白名单", "value": "allow" },
            ])
        );
    }

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 表格节点：`body[0]` 就是表格（不再套 card，避免多画一圈边框）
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

    /// 新建按钮：表格工具栏里文案为「新建隧道」的那个（前面只有「刷新」）
    ///
    /// 页头不放新建（工具按钮贴表格右上），这条断言守着「不在页头」。
    fn create_button(schema: &Value) -> &Value {
        assert!(
            schema["content"].get("actions").is_none(),
            "页头没有动作：新建已移进表格工具栏"
        );
        table_node(schema)["content"]["toolbar"]
            .as_array()
            .expect("表格有工具栏")
            .iter()
            .find(|node| node["props"]["text"] == "新建隧道")
            .expect("工具栏里有「新建隧道」")
    }

    fn create_form(schema: &Value) -> Value {
        chain(create_button(schema))[0]["content"]["body"][0].clone()
    }

    /// 「管理」抽屉里的操作按钮（按文案找）
    fn manage_button(schema: &Value, label: &str) -> Value {
        // 行内按钮顺序：连接 / 管理
        let manage = &chain(&row_buttons(schema)[1])[0];
        assert_eq!(manage["type"], "drawer");
        manage["content"]["body"]
            .as_array()
            .expect("管理抽屉有正文")
            .iter()
            .flat_map(|node| node["body"].as_array().into_iter().flatten())
            .find(|button| button["props"]["text"] == label)
            .unwrap_or_else(|| panic!("管理抽屉里没有「{label}」按钮"))
            .clone()
    }

    /// 列单元格里的铅笔图标按钮打开的图层（列 body = flex，`body[1]` 是 tooltip 包着图标按钮）
    fn cell_edit_layer(schema: &Value, key: &str) -> Value {
        let columns = table_node(schema)["props"]["columns"].as_array().unwrap();
        let cell = &columns
            .iter()
            .find(|c| c["key"] == key)
            .unwrap_or_else(|| panic!("缺列 {key}"))["body"];
        // 图标按钮外有 tooltip 包装：tooltip.content.body[0]
        let edit_btn = &cell["body"][1]["content"]["body"][0];
        assert_eq!(
            edit_btn["props"]["icon"], "mdi-pencil",
            "{key} 列用铅笔图标"
        );
        assert_eq!(edit_btn["props"]["text"], "修改", "图标按钮的无障碍名称");
        let edit = &chain(edit_btn)[0];
        assert_eq!(edit["type"], "drawer", "{key} 列的修改按钮要开抽屉");
        edit.clone()
    }

    /// 「来源限制」列修改按钮打开的抽屉（body[0] 是三态表单）
    fn policy_drawer(schema: &Value) -> Value {
        cell_edit_layer(schema, "policy")
    }

    /// 「定时」列修改按钮打开的抽屉
    fn schedule_drawer(schema: &Value) -> Value {
        cell_edit_layer(schema, "schedule")
    }

    /// 抽屉页脚里的按钮数组
    fn footer_buttons(layer: &Value) -> Vec<Value> {
        layer["content"]["footer"]
            .as_array()
            .unwrap_or_else(|| panic!("图层没有 footer：{}", layer["props"]["title"]))
            .clone()
    }

    /// 表单字段名清单（两层 grid 都拍平）
    fn field_names(form: &Value) -> Vec<String> {
        form["body"]
            .as_array()
            .expect("表单有字段")
            .iter()
            .map(|node| node["props"]["name"].as_str().unwrap_or("?").to_string())
            .collect()
    }

    #[test]
    fn create_is_a_dialog_and_posts_the_whole_form() {
        let schema = schema();
        let button = create_button(&schema);
        assert_eq!(button["props"]["text"], "新建隧道");
        let open = chain(button);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["type"], "dialog");
        let form = create_form(&schema);
        assert_eq!(form["type"], "form");
        // 没有一次性密钥要展示，走 api 模式即可（本地校验 → 请求 → 提示）
        assert!(form["props"].get("submitMode").is_none());
        assert_eq!(form["props"]["api"]["method"], "POST");
        assert_eq!(form["props"]["api"]["url"], "/api/tunnels");
        // 成功后关弹窗 + 刷新必须并发（串行会被 close 截断）
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
        let names = field_names(&form);
        for required in [
            "client_id",
            "name",
            "kind",
            "target_host",
            "target_port",
            "public_port",
            "sni_host",
            "protocol",
            "proxy_proto",
        ] {
            assert!(
                names.contains(&required.to_string()),
                "缺字段 {required}：{names:?}"
            );
        }
        // 来源 IP / 国家规则与拒绝入表不在新建表单里：新建默认
        // 「不启用 / 跟随全局」（后端缺省），要配置走「来源限制」列的修改按钮。
        // 限速 / 并发上限也不出现在新建弹窗（表单只保留最小字段），
        // 隐藏时按默认 0 = 不限创建（后端 `unwrap_or(0)`）。
        for removed in [
            "ip_mode",
            "ip_text",
            "country_mode",
            "country_list",
            "log_denied",
            "rate_kbps",
            "max_conns",
        ] {
            assert!(
                !names.contains(&removed.to_string()),
                "新建表单不该有 {removed}"
            );
        }
        assert!(
            form["props"].get("submitData").is_none(),
            "没有折算列要覆盖"
        );
        assert!(form.get("data").is_none(), "没有派生初值要种子化");
    }

    /// 「来源限制」列修改按钮打开的三态编辑抽屉：IP / 国家是三态 + 单个国家多选输入
    #[test]
    fn rule_editor_is_three_state_with_one_country_input() {
        let schema = schema();
        let drawer = policy_drawer(&schema);
        assert_eq!(drawer["props"]["width"], 600);
        let form = &drawer["content"]["body"][0];
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/tunnels/${record.id}");
        let field = |name: &str| {
            form["body"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["props"]["name"] == name)
                .unwrap_or_else(|| panic!("缺字段 {name}"))
                .clone()
        };
        for name in ["ip_mode", "country_mode"] {
            let radio = field(name);
            assert_eq!(radio["type"], "radio");
            let values: Vec<&str> = radio["data"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["value"].as_str().unwrap())
                .collect();
            assert_eq!(values, vec!["none", "deny", "allow"], "{name}");
        }
        // 输入框只在选中白/黑名单时出现
        assert_eq!(field("ip_text")["visibleOn"], "${ip_mode !== 'none'}");
        // 整行排布：不做两列栅格，所有字段都不带半宽 span（初始只有 IP 三态 / 国家三态 /
        // 拒绝入表三项，两列会把第三项挤成半宽孤行）
        assert!(form["props"].get("layout").is_none(), "不再走 grid 两列");
        assert!(form["props"].get("columns").is_none());
        for node in form["body"].as_array().unwrap() {
            assert!(
                node["props"].get("span").is_none(),
                "来源限制字段应整行排布：{}",
                node["props"]["name"]
            );
        }
        // 保存 / 取消在图层页脚（不是表单 content.actions）
        assert!(form["content"].get("actions").is_none());
        let footer = footer_buttons(&drawer);
        let labels: Vec<&str> = footer
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["取消", "保存"]);
        assert_eq!(footer[0]["action"]["type"], "close");
        assert_eq!(footer[1]["action"]["type"], "submit");
        // 国家只留一个自动补全多选：候选是全部 ISO 码，选项形状是 autocomplete 的 title/value
        let countries = field("country_list");
        assert_eq!(countries["type"], "autocomplete");
        assert_eq!(countries["visibleOn"], "${country_mode !== 'none'}");
        assert_eq!(countries["props"]["multiple"], true);
        let items = countries["data"]["items"].as_array().unwrap();
        assert!(items.len() > 200, "候选应是全部 ISO 码：{}", items.len());
        assert_eq!(items[0]["title"], items[0]["value"]);
        // 初值走 dataExp（18 册 §9）：抽屉打开时 record 已就位，派生键按值求值
        assert_eq!(form["data"], "${record}");
        assert_eq!(
            form["dataExp"]["country_mode"],
            "${record.allow_countries ? 'allow' : (record.deny_countries ? 'deny' : 'none')}"
        );
        // 提交映射只写选中的一列、另一列显式清空（「不启用」必须能清空旧名单）
        let submit = &form["props"]["submitData"];
        assert!(submit["allow_cidrs"].as_str().unwrap().contains("ip_mode"));
        assert!(
            submit["deny_countries"]
                .as_str()
                .unwrap()
                .contains("country_mode")
        );
        // 上一版的两个输入必须彻底消失（同一个值不要两个入口）
        let text = serde_json::to_string(&form).unwrap();
        assert!(!text.contains("country_picks"), "{text}");
        assert!(!text.contains("country_text"), "{text}");
    }

    /// 拒绝入表下拉：三态、缺省跟随全局（15 册 §5.3）——在「来源限制」修改抽屉里
    #[test]
    fn log_denied_select_is_three_state() {
        let schema = schema();
        let form = &policy_drawer(&schema)["content"]["body"][0];
        let select = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "log_denied")
            .expect("policy drawer 有 log_denied");
        assert_eq!(select["props"]["defaultValue"], -1);
        let items = select["data"]["items"].as_array().unwrap();
        let values: Vec<i64> = items
            .iter()
            .map(|item| item["value"].as_i64().unwrap())
            .collect();
        assert_eq!(values, vec![-1, 1, 0]);
    }

    #[test]
    fn client_select_loads_options_from_the_clients_api() {
        let schema = schema();
        let form = create_form(&schema);
        let select = &form["body"][0];
        assert_eq!(select["props"]["name"], "client_id");
        // 1.9.7 起远程选项走节点顶层 `source`（响应数组落数据域 `items`）
        assert_eq!(select["source"]["url"], "/api/clients");
        assert!(select["props"].get("items").is_none());
        assert_eq!(select["props"]["itemTitle"], "name");
        assert_eq!(select["props"]["itemValue"], "id");
    }

    /// 写操作表单不写静态 errorMessage：默认请求把服务端 4xx 的 `message` 放进
    /// `ApiError.message`，表单缺省分支直接展示真实原因；静态猜谜列表会盖住它
    #[test]
    fn tunnel_forms_surface_the_server_error_message() {
        let schema = schema();
        let create = create_form(&schema);
        assert!(create["props"].get("errorMessage").is_none());
        let edit = &chain(&manage_button(&schema, "编辑"))[0];
        assert!(
            edit["content"]["body"][0]["props"]
                .get("errorMessage")
                .is_none()
        );
        let policy = policy_drawer(&schema);
        assert!(
            policy["content"]["body"][0]["props"]
                .get("errorMessage")
                .is_none()
        );
        // 公网端口提示写明默认区间：区间外端口（如 42782）是新建失败最常见的原因
        let port = create["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "public_port")
            .expect("create form 有 public_port");
        let hint = port["props"]["hint"].as_str().unwrap();
        assert!(hint.contains("10000–20000"), "{hint}");
    }

    #[test]
    fn sni_host_is_required_only_for_sni() {
        let schema = schema();
        let form = create_form(&schema);
        let sni = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "sni_host")
            .expect("create form 有 sni_host");
        // 隐藏字段不能靠 required 卡提交，只能靠 validator 判协议
        assert!(sni["props"].get("required").is_none());
        assert_eq!(
            sni["props"]["rules"]["validator"],
            "${values.kind !== 'sni' || !!value}"
        );
        // 显隐走平铺数据域；写成 values.kind 会让字段永远不显示（回归）
        assert_eq!(sni["visibleOn"], "${kind === 'sni'}");
        assert_eq!(sni["props"]["label"], "域名");
    }

    /// 域名隧道协议字段：新建默认 both + 按 kind 显隐；编辑按 record.kind 显隐且可改（D5-B）
    #[test]
    fn protocol_field_defaults_to_both_and_is_editable() {
        let schema = schema();
        let form = create_form(&schema);
        let protocol = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "protocol")
            .expect("create form 有 protocol");
        assert_eq!(protocol["props"]["defaultValue"], "both");
        assert_eq!(protocol["visibleOn"], "${kind === 'sni'}");
        let values: Vec<&str> = protocol["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["tls", "http", "both"]);
        // 列表协议列与下拉把 sni 显示为「域名」
        let text = serde_json::to_string(&schema).unwrap();
        assert!(text.contains("\"sni\":\"域名\""), "协议列映射应为域名");
        assert!(text.contains("域名（HTTP / HTTPS）"), "类型下拉文案");
        // 编辑抽屉：域名只读、协议可改
        let edit = &chain(&manage_button(&schema, "编辑"))[0];
        let edit_form = &edit["content"]["body"][0];
        let edit_protocol = edit_form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "protocol")
            .expect("编辑表单有 protocol");
        assert_eq!(edit_protocol["visibleOn"], "${record.kind === 'sni'}");
        assert!(edit_protocol["props"].get("readonly").is_none());
    }

    /// 列表筛选全在表头弹窗里：名称列搜索面板（关键字 + 客户端）、协议 / 状态漏斗
    #[test]
    fn list_filters_live_in_header_popups_with_a_toolbar() {
        let schema = schema();
        let table = table_node(&schema);
        assert_eq!(table["type"], "query-table");
        assert_eq!(table["dataExp"]["items"], "${items}");
        // fillHeight 走内核默认（true）：表头表尾固定、只滚中间
        assert!(
            table["props"].get("fillHeight").is_none(),
            "不要显式关掉 fillHeight"
        );
        assert!(
            table["content"].get("filter").is_none(),
            "表格上方不再有筛选条"
        );
        // 列表不自刷新，刷新按钮在工具栏里
        assert!(schema["source"].get("autoRefresh").is_none());
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        // 工具栏 = 刷新 + 新建（不再放统计摘要）
        assert_eq!(toolbar.len(), 2, "工具栏 = 刷新 + 新建");
        assert_eq!(toolbar[0]["props"]["text"], "刷新");
        assert_eq!(toolbar[0]["action"]["type"], "refreshPage");
        assert_eq!(toolbar[1]["props"]["text"], "新建隧道");

        let columns = table["props"]["columns"].as_array().unwrap();
        let by_key = |key: &str| columns.iter().find(|c| c["key"] == key).unwrap();
        assert_eq!(by_key("kind")["filterable"], true);
        assert_eq!(by_key("state")["filterable"], true);
        // 搜索框字段名必须是行字段（`keywords` 在本地模式下会被当成不存在的列）
        let panel = serde_json::to_string(&by_key("name")["searchable"]).unwrap();
        for field in ["name", "client_name"] {
            assert!(
                panel.contains(&format!("\"name\":\"{field}\"")),
                "表头搜索面板缺 {field}"
            );
        }
        assert!(
            !panel.contains("keywords"),
            "本地模式下 keywords 会筛掉所有行"
        );
        // 公网地址 / 目标合并列也有自己的搜索面板（两个行字段）
        let addr = serde_json::to_string(&by_key("public_addr")["searchable"]).unwrap();
        assert!(addr.contains("\"name\":\"public_addr\""), "{addr}");
        assert!(addr.contains("\"name\":\"target\""), "{addr}");
    }

    #[test]
    fn edit_drawer_patches_and_never_sends_readonly_kind() {
        let edit = &chain(&manage_button(&schema(), "编辑"))[0];
        assert_eq!(edit["type"], "drawer");
        let form = &edit["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/tunnels/${record.id}");
        // 初值必须是**字符串表达式**：内核 Form 只对 `data` 整体求值一次，对象里的
        // `${}` 不逐项求值（会原样显示成表达式原文）
        assert_eq!(form["data"], "${record}");
        assert!(form["props"].get("initialValues").is_none());
        // 协议（kind）创建时定死：编辑表单里没有 kind；域名只读展示、协议可改（D5-B）
        let names = field_names(form);
        assert!(
            !names.contains(&"kind".to_string()),
            "编辑表单不该带协议类型"
        );
        assert!(
            names.contains(&"protocol".to_string()),
            "编辑表单要能改域名协议"
        );
        // 启停不在编辑表单里（「管理」抽屉已有停用 / 启用按钮，不重复）
        assert!(
            !names.contains(&"enabled".to_string()),
            "编辑表单不该再有 enabled 开关"
        );
        // 编辑仍保留限额三项（新建隐藏的限速 / 并发上限在这里可改）
        for kept in ["rate_kbps", "max_conns", "proxy_proto"] {
            assert!(names.contains(&kept.to_string()), "编辑表单缺 {kept}");
        }
        // 保存 / 取消在图层页脚
        assert!(form["content"].get("actions").is_none());
        let footer = footer_buttons(edit);
        let labels: Vec<&str> = footer
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["取消", "保存"]);
        assert_eq!(footer[0]["action"]["type"], "close");
        assert_eq!(footer[1]["action"]["type"], "submit");
        // 来源 IP / 国家规则与拒绝入表由「来源限制」列的修改按钮维护：
        // 编辑抽屉里不该再有它们，也没有对应的折算提交
        for moved in [
            "ip_mode",
            "ip_text",
            "country_mode",
            "country_list",
            "log_denied",
        ] {
            assert!(
                !names.contains(&moved.to_string()),
                "编辑表单不该有 {moved}"
            );
        }
        assert!(form["props"].get("submitData").is_none());
        assert!(form.get("dataExp").is_none());
        // 它叠在「管理」抽屉上面：收尾并发关两层 + 刷新
        let closing = form["props"]["onSuccess"][0]["props"]["actions"]
            .as_array()
            .unwrap();
        assert_eq!(closing.len(), 3);
        assert_eq!(closing[0]["type"], "close");
        assert_eq!(closing[2]["type"], "refreshPage");
    }

    /// 「连接」抽屉：source 带 tunnel_id、不带 stage（15 册 §5.3）；表格不套 card
    #[test]
    fn connections_drawer_filters_by_tunnel_only() {
        let schema = schema();
        let connections = &chain(&row_buttons(&schema)[0])[0];
        assert_eq!(connections["type"], "drawer");
        assert_eq!(connections["props"]["data"]["record"], "${record}");
        // body[0] 直接是 query-table（不再包 card，避免多一圈边框；表头表尾固定）
        let table = &connections["content"]["body"][0];
        assert_eq!(table["type"], "query-table");
        // source 与 items 不能同节点（1.9.5 契约 SOURCE_ITEMS_IGNORED）
        assert!(
            table["props"].get("items").is_none(),
            "1.9.7 起不再有 props.items"
        );
        let source = &table["source"];
        let url = source["url"].as_str().unwrap();
        assert!(
            url.contains("/api/logs/connections?tunnel_id=${record.id}"),
            "{url}"
        );
        assert!(
            !url.contains("stage"),
            "单隧道视图不带 stage，正常与拒绝一起看: {url}"
        );
        // 抽屉不自刷新：手动刷新在表格工具栏里，走节点 id 的 reload 指令
        assert!(source.get("autoRefresh").is_none());
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(toolbar.len(), 1, "工具栏 = 刷新");
        assert_eq!(toolbar[0]["props"]["text"], "刷新");
        assert_eq!(toolbar[0]["action"]["type"], "invoke");
        assert_eq!(
            toolbar[0]["action"]["props"]["component"],
            "tunnels-connections-table"
        );
        assert_eq!(toolbar[0]["action"]["props"]["command"], "reload");
        // 结果列：chip + 完整原因副行（拒绝/失败都能看到为什么）
        let columns = table["props"]["columns"].as_array().unwrap();
        let result = columns
            .iter()
            .find(|c| c["key"] == "result")
            .expect("结果列存在");
        let stack = result["body"]["body"].as_array().unwrap();
        assert!(stack.len() >= 2, "结果列要有原因副行");
    }

    /// 行操作只剩「连接 / 管理」；来源限制与定时改由各自列里的修改按钮维护
    #[test]
    fn row_actions_are_two_buttons_and_the_rest_live_in_the_manage_drawer() {
        let schema = schema();
        let buttons = row_buttons(&schema);
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["连接", "管理"]);
        for button in &buttons {
            assert!(!chain(button).is_empty(), "空动作链等于没按钮");
            assert!(button["props"].get("action").is_none(), "action 不进 props");
        }
        // 「复制地址」是单步 copy 动作
        let copy = chain(&manage_button(&schema, "复制地址"));
        assert_eq!(copy[0]["type"], "copy");
        assert_eq!(copy[0]["props"]["text"], "${record.public_addr}");
        // 停用与启用互斥，且停用前要确认；收尾关「管理」抽屉并刷新
        let disable = manage_button(&schema, "停用");
        assert_eq!(disable["visibleOn"], "${record.enabled}");
        let disable_chain = chain(&disable);
        assert_eq!(disable_chain[0]["type"], "confirm");
        assert_eq!(disable_chain[1]["props"]["api"]["data"]["enabled"], false);
        assert_eq!(disable_chain[2]["type"], "parallel");
        let enable = manage_button(&schema, "启用");
        assert_eq!(enable["visibleOn"], "${!record.enabled}");
        let enable_chain = chain(&enable);
        assert_eq!(enable_chain[0]["type"], "request");
        assert_eq!(enable_chain[1]["type"], "parallel");
        // 删除：确认（红色）→ DELETE → 关抽屉 + 刷新
        let delete = chain(&manage_button(&schema, "删除"));
        assert_eq!(delete[0]["props"]["color"], "error");
        assert_eq!(delete[1]["props"]["api"]["method"], "DELETE");
        assert_eq!(
            delete[1]["props"]["api"]["url"],
            "/api/tunnels/${record.id}"
        );
        assert_eq!(delete[2]["type"], "parallel");
    }

    /// 来源限制 / 定时两列：摘要在左、铅笔图标按钮在右；名称列不再有定时摘要副行
    #[test]
    fn policy_and_schedule_columns_have_inline_edit_buttons() {
        let schema = schema();
        let columns = table_node(&schema)["props"]["columns"].as_array().unwrap();
        let name =
            serde_json::to_string(&columns.iter().find(|c| c["key"] == "name").unwrap()).unwrap();
        assert!(!name.contains("定时"), "名称列不再有定时摘要副行：{name}");
        // 来源限制列摘要用内置 CONCAT_WS + SPLIT 统计四类名单（不再混限额）
        let policy =
            serde_json::to_string(&columns.iter().find(|c| c["key"] == "policy").unwrap()).unwrap();
        assert!(policy.contains("CONCAT_WS"), "{policy}");
        assert!(
            policy.contains("SPLIT(record.allow_cidrs, ',', true)"),
            "{policy}"
        );
        assert!(!policy.contains("tunnelPolicy"), "{policy}");
        // 单元格 Flex 用 noMargin 关掉内核默认 mb-4（否则内容偏上、同列错位）
        let policy_col = columns.iter().find(|c| c["key"] == "policy").unwrap();
        assert_eq!(policy_col["body"]["props"]["noMargin"], true);
        assert!(policy_col["body"]["style"].get("marginBottom").is_none());
        // 图标按钮 + tooltip 说明（不显示「修改」文字，省出宽度给摘要）
        let policy_edit = &policy_col["body"]["body"][1];
        assert_eq!(policy_edit["type"], "tooltip");
        assert_eq!(policy_edit["props"]["text"], "修改来源限制");
        assert_eq!(
            policy_edit["content"]["body"][0]["props"]["icon"],
            "mdi-pencil"
        );
        // 定时列：摘要 + 修改按钮打开 80vw 宽的规则抽屉
        let schedule_col = columns.iter().find(|c| c["key"] == "schedule").unwrap();
        let drawer = schedule_drawer(&schema);
        assert_eq!(drawer["props"]["width"], "80vw");
        assert_eq!(
            drawer["content"]["body"][0]["source"]["url"],
            "/api/tunnels/${record.id}/schedules"
        );
        // 两行展示：条数与「下次执行」分行，不再挤在一行被截成「下次 202…」；
        // 全局暂停时有独立的「全局暂停」行（优先于下次时间）
        let lines = schedule_col["body"]["body"][0]["body"]
            .as_array()
            .expect("定时列是竖向两行/三节点");
        assert_eq!(lines.len(), 3);
        let text_of = |node: &Value| node["props"]["text"].as_str().unwrap_or("").to_string();
        assert!(text_of(&lines[0]).contains("record.schedule_count"));
        assert!(text_of(&lines[0]).contains("record.schedule_enabled"));
        assert_eq!(text_of(&lines[1]), "全局暂停");
        assert!(
            lines[1]["visibleOn"]
                .as_str()
                .unwrap_or("")
                .contains("schedule_paused")
        );
        assert!(text_of(&lines[2]).contains("DATE_FORMAT(record.schedule_next_at"));
        assert!(text_of(&lines[2]).contains("record.schedule_next_action"));
        assert!(
            lines[2]["visibleOn"]
                .as_str()
                .unwrap_or("")
                .contains("record.schedule_next_at")
        );
        // 列宽与截断宽度：完整「下次 12-15 18:00:00 关」不被截断
        assert_eq!(schedule_col["width"], 230);
        assert!(serde_json::to_string(&lines).unwrap().contains("172px"));
        let schedule_edit = &schedule_col["body"]["body"][1];
        assert_eq!(schedule_edit["type"], "tooltip");
        assert_eq!(schedule_edit["props"]["text"], "修改定时规则");
        assert_eq!(
            schedule_edit["content"]["body"][0]["props"]["icon"],
            "mdi-pencil"
        );
        // 定时摘要 / 下次时间已收回 Schema 表达式，外壳不再保留对应 helper
        let shell = include_str!("../../../ui/shell.html");
        for legacy in [
            "scheduleHead",
            "scheduleNextText",
            "scheduleSummary",
            "fmtScheduleTime",
        ] {
            assert!(!shell.contains(legacy), "shell.html 不应再有 {legacy}");
        }
    }

    /// 隧道列副行只显示归属客户端（SNI 域名由公网地址列承载）；连接副行改为「活动 / 总连接」
    #[test]
    fn tunnel_cells_show_sni_as_public_addr_and_active_over_total() {
        let schema = schema();
        let columns = table_node(&schema)["props"]["columns"].as_array().unwrap();
        let name =
            serde_json::to_string(&columns.iter().find(|c| c["key"] == "name").unwrap()).unwrap();
        assert!(!name.contains("SNI"), "隧道列不再拼 SNI：{name}");
        assert!(
            !name.contains("sni_host"),
            "隧道列不再引用 sni_host：{name}"
        );
        assert!(name.contains("服务端自身"), "{name}");

        let stats =
            serde_json::to_string(&columns.iter().find(|c| c["key"] == "stats").unwrap()).unwrap();
        assert!(
            stats.contains("active_streams || 0) + ' / ' + (record.stats?.total_streams"),
            "{stats}"
        );
        assert!(
            !stats.contains("'连接 '"),
            "旧「连接 N · 活动 M」格式已移除：{stats}"
        );
        assert!(stats.contains("丢弃"), "有丢弃时仍追加条数：{stats}");

        // 公网地址列直接展示接口下发的 public_addr（域名隧道由服务端拼为 域名:端口）
        let public_addr =
            serde_json::to_string(&columns.iter().find(|c| c["key"] == "public_addr").unwrap())
                .unwrap();
        assert!(
            public_addr.contains("\"${record.public_addr}\""),
            "{public_addr}"
        );

        // 管理抽屉：公网地址 / 复制地址共用 public_addr，客户端字段不再混入 SNI
        let manage = &chain(&row_buttons(&schema)[1])[0];
        let manage_text = serde_json::to_string(manage).unwrap();
        assert!(manage_text.contains("连接（活动 / 总数）"), "{manage_text}");
        // 协议下拉里「HTTPS（按 SNI）」是正常文案，这里只盯不再拼接 SNI 域名
        assert!(!manage_text.contains(" · SNI "), "{manage_text}");
    }
}
