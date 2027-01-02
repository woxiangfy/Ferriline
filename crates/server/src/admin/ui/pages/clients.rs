//! 客户端页：接入身份、凭据与单机策略。
//!
//! 交互约定：
//!
//! - **新增与编辑走弹窗**：新建走页头按钮 → `dialog` 表单 → 创建成功后在弹窗上叠接入码
//!   弹窗（`dismiss_layers(2)` 一次关两层并刷新，见 `parts::dismiss_layers`）；改名与备注
//!   由名称列点击打开；
//! - **重新签发接入码必须先确认**：服务端只存 token 哈希，取码 = 轮换，旧码进入宽限期——
//!   直接点击就换码曾被当成「查看接入码」，误操作成本太高，确认框写清后果；
//! - 首次接入时限 / 凭据有效期、踢下线、单机策略（接入方式 / 隧道类型 / IP 白名单 /
//!   目标白名单 / 并发流）、该客户端的隧道（用表头漏斗按客户端筛选，不给 `/api/tunnels` 加参数）。
//!
//! 写操作的三条约定（16 册 §15）仍然成立：
//!
//! 1. `action` 是**节点级**能力，不进 `props`（见 [`super::super::node::Node::action`]）；
//! 2. 成功后一律刷新：页面 `source` 是唯一数据来源，不手工往表里塞行；
//! 3. 破坏性操作先 `confirm`，取消即中止整条链（不需要写 `onError`）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    button, carrier_labels, clip, clip_mono, clip_muted_if, close, code_block, confirm,
    create_button, dialog, dialog_w, dismiss, dismiss_layers, drawer_w, footer_cancel_save, half,
    method_list_expr, mono, muted_if, persistent, property, query_table, refresh_button,
    reload_button, row_actions, row_button, search_field, search_panel, stack_w, status,
    tile_actions, tile_button,
};

/// 接入方式列 / 抽屉字段：在线时多路并排，离线时回退最近一次接入方式
fn carriers_expr() -> String {
    format!(
        "${{record.local ? '服务端直连目标' : ({} || '未接入过')}}",
        method_list_expr("record.carriers", Some("record.last_carrier"))
    )
}

pub fn schema(ctx: &UiCtx) -> Value {
    let carriers = carriers_expr();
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
            "width": 170,
            // 表头放大镜：名称 / 备注按行字段做包含匹配
            "searchable": search_panel(vec![
                search_field("name", "名称包含"),
                search_field("remark", "备注包含"),
            ]),
            "body": stack_w(vec![
                // 名称即编辑入口：点击弹出改名与备注的弹窗；
                // 内置归属不能改名，只显示纯文本
                name_cell(ctx),
                text("服务端自身").visible_on("${record.local}").build(),
                // 内置归属不显示备注：名称 + 「服务端直连目标」已说清楚。
                clip_muted_if("${record.remark}", 154, "${!record.local && record.remark}"),
            ], 154),
        },
        {
            "key": "status",
            "label": "状态",
            "width": 96,
            // 表头漏斗按去重值多选；mapping 同时给选项文案与导出兜底
            "filterable": true,
            "mapping": { "local": "内置", "online": "在线", "offline": "离线", "disabled": "已停用" },
            "body": status("${record.status}", json!({
                "local": { "text": "内置", "color": "info" },
                "online": { "text": "在线", "color": "success" },
                "offline": { "text": "离线", "color": "secondary" },
                "disabled": { "text": "已停用", "color": "warning" }
            })),
        },
        {
            "key": "tunnels",
            "label": "隧道",
            "width": 96,
            "align": "end",
            // 数量即入口：点数量弹出这台客户端名下的全部隧道；
            // 操作列的「隧道」按钮随之取消
            "body": Node::new("button")
                .prop("text", "${record.tunnels | number} 条")
                .prop("variant", "text")
                .prop("size", "small")
                .prop("density", "compact")
                .prop("color", "primary")
                // 动作必须走 `onEvent` 链：节点级 `action` 打开的图层不在内核的
                // 可关闭 overlay 栈里（Esc 关不掉，浏览器实测）
                .on("click", json!({ "actions": [detail_action(ctx)] }))
                .test_id("clients-tunnels")
                .build(),
        },
        {
            "key": "carriers",
            "label": "接入方式",
            "width": 170,
            "body": clip_mono(&carriers, 154),
        },
        {
            "key": "client_version",
            "label": "版本",
            "width": 96,
            // 主机名不展示：列表只留版本，主机名仍在「管理」抽屉里
            "body": clip("${record.client_version || '-'}", 80),
        },
        {
            "key": "last_peer",
            "label": "IP 地址",
            "width": 116,
            // 表头放大镜：按行字段包含匹配（`1.2.3.4` 能命中 `1.2.3.4:5678`）
            "searchable": search_panel(vec![search_field("last_peer", "IP 包含")]),
            "body": clip_mono("${peerIp(record.last_peer) || '-'}", 100),
        },
        {
            "key": "rtt_ms",
            "label": "延迟",
            "width": 76,
            "align": "end",
            "body": text("${record.rtt_ms ? record.rtt_ms + ' ms' : '-'}").build(),
        }
    ]);

    Node::new("page")
        .data(json!({ "CARRIER_LABELS": carrier_labels() }))
        // 列表不自刷新：刷新按钮在表格工具栏里
        .source(ctx.url("/api/clients"))
        // 不套 card、不写表格 title：页面标题由顶栏路由 meta 承担，工具栏只留刷新与新建
        .body([query_table(
            columns,
            Some("还没有登记任何客户端"),
            vec![
                refresh_button(),
                create_button("新建客户端", create_dialog(ctx), "clients-create"),
            ],
        )
        // IP 列的表头弹窗在列定义里（`searchable`）
        .data_exp_items("${items}")
        .prop("rowKey", "id")
        .content("rowActions", [row_actions_cell(ctx)])
        .test_id("clients-table")])
        .build()
}

/// 新建弹窗：创建成功后接入码弹窗**叠在同一层栈上**
///
/// 不提前关弹窗的原因（16 册 §15.2-2 实测）：`close` 会截断所在动作链，「先关弹窗
/// 再开接入码弹窗」走不通。顺序反过来是稳的：表单提交链发出请求 → 叠开接入码弹窗，
/// 接入码弹窗的「完成」用 `dismiss_layers(2)` 同步关两层并刷新（`parts` 里有内核依据）。
fn create_dialog(ctx: &UiCtx) -> Value {
    dialog_w(
        "新建客户端",
        600,
        // 判重清单来自列表接口（`names`）：随弹窗作用域带进表单的字段规则
        json!({ "taken": "${names}" }),
        vec![create_form(ctx)],
        vec![],
    )
}

/// 新建表单：名称 + 两个时效 + 备注
///
/// 事件模式：提交交给我们编排，才能把响应里的接入码拿出来展示。
fn create_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        // 事件模式：提交交给我们编排，才能把响应里的接入码拿出来展示
        .prop("submitMode", "event")
        .prop("actionsAlign", "end")
        .body([
            name_field(),
            half(
                Node::new("number")
                    .prop("name", "enroll_ttl_hours")
                    .prop("label", "首次接入时限（小时）")
                    .prop("min", 0)
                    .prop("defaultValue", 0)
                    .prop("hint", "超时仍未接入则接入码作废；0 = 不限"),
            ),
            half(
                Node::new("number")
                    .prop("name", "token_ttl_days")
                    .prop("label", "凭据有效期（天）")
                    .prop("min", 0)
                    .prop("defaultValue", 0)
                    .prop("hint", "到期后客户端无法再接入；0 = 不限"),
            ),
            remark_field(),
        ])
        .content(
            "actions",
            [
                Node::new("button")
                    .prop("text", "创建并生成接入码")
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
                                "url": ctx.url("/api/clients"),
                                // 提交事件的作用域里只有 `values`（表单字段集合），没有单独的 ${name}
                                "data": "${values}",
                            },
                            // 接入码只在响应里出现一次：先落到动作作用域，再交给弹窗
                            "assign": "issued",
                            "messages": { "success": "客户端已创建" },
                        },
                    },
                    // 叠开接入码弹窗（弹窗上面再叠一层）；完成后一次关两层
                    invite_dialog("接入码", "${issued.client.name}", 2),
                ],
            }),
        )
}

/// 行操作：「命令」+「管理」
///
/// 上一版把七个动作平铺在行内，「操作」列吃掉近 500px，数据列被挤成竖排（16 册 §19.1）。
/// 现在「隧道」入口在数量列（点数量看名下隧道）、「改名」入口在名称列（点名称改名称与
/// 备注）；「命令」按 `command_ready` 置灰并用 `command_block_reason` 说明原因。
fn row_actions_cell(ctx: &UiCtx) -> Node {
    // 内核不支持节点级 disabledOn：就绪与不可用拆成两个互斥可见的按钮，
    // 不可用那个静态置灰并用 tooltip 按 command_block_reason 解释。
    let ready_button = row_button("命令", command_chain(ctx))
        .visible_on("${record.command_ready}")
        .test_id("clients-command");
    let ready_tip = Node::new("tooltip")
        .prop("text", "向该客户端下发命令")
        .prop("location", "top")
        .content("body", [ready_button])
        .build();
    let blocked_button = Node::new("button")
        .prop("text", "命令")
        .prop("variant", "text")
        .prop("size", "small")
        .prop("density", "compact")
        .prop("disabled", true)
        .style(json!({ "whiteSpace": "nowrap" }))
        .test_id("clients-command-blocked");
    let blocked_tip = Node::new("tooltip")
        .prop("text", command_block_expr())
        .prop("location", "top")
        .content("body", [blocked_button])
        .visible_on("${!record.command_ready}")
        .build();
    row_actions(vec![
        Node::from(ready_tip),
        Node::from(blocked_tip),
        row_button("管理", json!([manage_action(ctx)])),
    ])
}

/// 「命令」按钮的悬停说明：就绪时提示可用，否则按优先级原因解释
fn command_block_expr() -> String {
    concat!(
        "${record.command_ready ? '向该客户端下发命令' : (",
        "record.command_block_reason === 'server_disabled' ? '服务端未开启命令通道（设置 → 命令通道）' : ",
        "record.command_block_reason === 'policy_disabled' ? '策略已禁止该客户端接收命令' : ",
        "record.command_block_reason === 'offline' ? '客户端不在线（或为内置「服务端自身」）' : ",
        "record.command_block_reason === 'no_secure_session' ? '没有加密会话（命令仅允许加密承载）' : ",
        "record.command_block_reason === 'no_capability' ? '客户端不支持 command.v1（请升级 frlc）' : ",
        "record.command_block_reason === 'busy' ? '已有在途命令，请等待结束' : '当前不可下发')}",
    )
    .to_string()
}

/// 名称单元格：普通客户端是可点击的名称（弹窗改名称与备注），内置归属是纯文本
fn name_cell(ctx: &UiCtx) -> Value {
    Node::new("button")
        .prop("text", "${record.name}")
        .prop("variant", "text")
        .prop("size", "small")
        .prop("density", "compact")
        // 长名截断：与列宽同限，换行会把行高顶起来
        .style(json!({ "maxWidth": "154px", "overflow": "hidden" }))
        .visible_on("${!record.local}")
        // 同「隧道」列：动作走 onEvent 链，图层才能被 Esc 关掉（节点级 action 不入栈）
        .on("click", json!({ "actions": [edit_action(ctx)] }))
        .test_id("clients-name-edit")
        .build()
}

/// 「管理」抽屉：键值表（这是什么）+ 一排操作按钮（能对它做什么）
///
/// 改名称与备注已提到名称列（点名称弹窗修改），这里不再有「编辑」；
/// 动作按钮的收尾一律是 [`dismiss`]（关掉本抽屉并刷新）；会再叠一层的动作（策略 /
/// 重新签发）在**那一层**收尾时关两层（[`dismiss_layers`]）——图层栈空了多关一层是无害的。
fn manage_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "管理客户端",
        520,
        json!({ "record": "${record}", "CARRIER_LABELS": carrier_labels() }),
        vec![
            property(json!([
                { "key": "id", "label": "ID", "content": "${'#' + record.id}", "copyable": true },
                {
                    "key": "status",
                    "label": "状态",
                    "content": status("${record.status}", json!({
                        "local": { "text": "内置", "color": "info" },
                        "online": { "text": "在线", "color": "success" },
                        "offline": { "text": "离线", "color": "secondary" },
                        "disabled": { "text": "已停用", "color": "warning" }
                    }))
                },
                { "key": "tunnels", "label": "隧道", "content": "${record.tunnels | number} 条" },
                {
                    "key": "carriers",
                    "label": "接入方式",
                    "content": carriers_expr(),
                    "span": 2
                },
                {
                    "key": "host",
                    "label": "主机 / 版本",
                    "content": "${(record.client_hostname || (record.local ? '本进程' : '未接入过')) + (record.client_version ? ' · ' + record.client_version : '')}",
                    "span": 2
                },
                { "key": "peer", "label": "IP 地址", "content": "${peerIp(record.last_peer) || '-'}" },
                { "key": "rtt", "label": "延迟", "content": "${record.rtt_ms ? record.rtt_ms + ' ms' : '-'}" },
                {
                    "key": "token",
                    "label": "凭据到期",
                    "content": "${record.local ? '不适用' : (record.token_expires_at ? FILTER(record.token_expires_at, 'ago') : '不限')}",
                    "span": 2
                },
                { "key": "remark", "label": "备注", "content": "${record.remark || '-'}", "span": 2 },
            ])),
            Node::new("divider"),
            Node::new("text")
                .prop("text", "操作")
                .prop("size", "small")
                .prop("color", "secondary"),
            tile_actions(vec![
                tile_button("策略", json!([policy_action(ctx)])),
                tile_button("重新签发", reenroll_chain(ctx)),
                tile_button("踢下线", kick_chain(ctx)).visible_on("${record.online}"),
                tile_button("停用", disable_chain(ctx)).visible_on("${record.enabled}"),
                tile_button("启用", enable_chain(ctx)).visible_on("${!record.enabled}"),
                tile_button("删除", delete_chain(ctx)).prop("color", "error"),
            ])
            .visible_on("${!record.local}"),
            // 内置归属没有凭据、不能改：把原因写出来，而不是只留一个空抽屉
            Node::new("alert")
                .prop("type", "info")
                .prop("variant", "tonal")
                .prop("density", "compact")
                .prop(
                    "text",
                    "内置归属「服务端自身」：它的隧道直连本机目标，不经过任何客户端，也没有接入码；不能改名、停用或删除。",
                )
                .visible_on("${record.local}"),
        ],
        vec![],
    )
}

/// 重新签发接入码：确认 → 轮换 → 接入码弹窗（叠在「管理」抽屉上面）
fn reenroll_chain(ctx: &UiCtx) -> Value {
    json!([
        // 库里只有 token 哈希：取码 = 轮换，旧码进入宽限期。必须先说清后果，
        // 否则「点开看看」就换掉了一个正在用的凭据
        confirm(
            "重新签发接入码？",
            "服务端只保存哈希，接入码无法回看：签发即轮换，旧码在宽限期内仍可用、\
             过期后失效；新码只在弹窗里显示这一次。",
            "重新签发",
            "warning",
        ),
        {
            "type": "request",
            "props": {
                "api": { "method": "GET", "url": ctx.url("/api/clients/${record.id}/enroll") },
                "assign": "issued",
                "messages": { "success": "已签发新接入码" },
            },
        },
        invite_dialog("新的接入码", "${record.name}", 2),
    ])
}

fn kick_chain(ctx: &UiCtx) -> Value {
    json!([
        confirm(
            "踢下线？",
            "该客户端的在线会话立即断开；客户端会按自己的重连策略自动重连。",
            "踢下线",
            "warning",
        ),
        {
            "type": "request",
            "props": {
                "api": { "method": "POST", "url": ctx.url("/api/clients/${record.id}/kick") },
                "messages": { "success": "已踢下线" },
            },
        },
        dismiss(),
    ])
}

fn disable_chain(ctx: &UiCtx) -> Value {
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
                    "url": ctx.url("/api/clients/${record.id}"),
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
        dismiss(),
    ])
}

/// 改名称与备注：名称列点击名称打开的弹窗，只改这两个字段
///
/// 启停走「管理」抽屉里的按钮（两件事分开，误点成本不同）。弹窗从表格单元格里打开、
/// 不叠层，所以成功后 [`dismiss`] 关一层即可；判重清单（`taken`）与原名（`original`）
/// 随弹窗作用域带进表单字段规则。
fn edit_action(ctx: &UiCtx) -> Value {
    dialog_w(
        "编辑客户端",
        480,
        json!({ "record": "${record}", "taken": "${names}", "original": "${record.name}" }),
        vec![
            Node::new("form")
                // 行作用域里的 record 当初始值：走节点级 `data`——内核 Form 对
                // `initialValues` 做**原始值**的 `typeof == 'object'` 检查，字符串表达式会被跳过
                .data(json!("${record}"))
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
                // 从名称列直接打开：只这一层，关掉并刷新
                .prop("onSuccess", json!([dismiss()])),
        ],
        vec![],
    )
}

/// 单机策略：接入方式 / 隧道类型 / IP 白名单 / 目标白名单 / 并发流
///
/// `PUT /api/clients/{id}/policy` 是**整体替换**语义：缺的字段按空值落库（空 = 不限制，
/// 等于放宽）。内核的 api 模式只发 dirty values（16 册 §16.2-9），会让没动过的白名单
/// 被静默清空——所以这里必须走事件模式、`data: "${values}"` 全量上送。
/// 名单类字段初值是数组、编辑后变字符串，两种形状服务端都收（见
/// `client_policy::normalize_form_json`）。
fn policy_action(ctx: &UiCtx) -> Value {
    persistent(drawer_w(
        "编辑策略",
        560,
        json!({ "record": "${record}" }),
        vec![
            Node::new("card")
                .prop("title", "客户端策略")
                .prop(
                    "subtitle",
                    "留空 = 不限制；只能比全局安全策略更严。改 IP 白名单会断开当前会话",
                )
                .body([policy_form(ctx)]),
        ],
        footer_cancel_save("保存策略"),
    ))
}

fn policy_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        // 初值走节点级 `dataExp`（逐键求值、字段按同名标识符回退）：Form 的 `data`
        // 快照只在 setup 取一次，而图层/卡片的 scope 在 setup 时还未必就绪——快照
        // 会永久是空（同安全策略「来源与国家」的坑）。`record` 由行数据带出，
        // `policy` 已随 `/api/clients` 下发。
        .data_exp(json!({
            "allowed_carriers": "${record.policy ? record.policy.allowed_carriers : []}",
            "allowed_kinds": "${record.policy ? record.policy.allowed_kinds : []}",
            "ip_allowlist": "${record.policy ? record.policy.ip_allowlist : []}",
            "target_allowlist": "${record.policy ? record.policy.target_allowlist : []}",
            "max_streams": "${record.policy ? record.policy.max_streams : 0}",
            "commands_disabled": "${record.policy ? !!record.policy.commands_disabled : false}",
        }))
        .prop("submitMode", "event")
        .body([
            half(
                Node::new("select")
                    .prop("name", "allowed_carriers")
                    .prop("label", "允许的接入方式")
                    .prop("multiple", true)
                    .prop("chips", true)
                    .prop("closableChips", true)
                    .data_items(json!([
                            { "label": "WSS", "value": "wss" },
                            { "label": "TLS", "value": "tls" },
                            { "label": "HTTP 升级", "value": "httpupgrade" },
                            { "label": "QUIC", "value": "quic" },
                            { "label": "明文 WS", "value": "ws" },
                            { "label": "明文 TCP", "value": "tcp" },
                        ]))
                    .prop("hint", "全不选 = 不限制"),
            ),
            half(
                Node::new("select")
                    .prop("name", "allowed_kinds")
                    .prop("label", "允许的隧道类型")
                    .prop("multiple", true)
                    .prop("chips", true)
                    .prop("closableChips", true)
                    .data_items(json!([
                            { "label": "TCP", "value": "tcp" },
                            { "label": "UDP", "value": "udp" },
                            { "label": "SNI", "value": "sni" },
                        ]))
                    .prop("hint", "全不选 = 不限制"),
            ),
            Node::new("textarea")
                .prop("name", "ip_allowlist")
                .prop("label", "IP 白名单")
                .prop("rows", 2)
                .prop("placeholder", "192.168.1.0/24, 10.0.0.8")
                .prop("hint", "CIDR 或单个 IP，逗号或换行分隔；留空 = 不限。变更保存后会断开该客户端当前会话"),
            Node::new("textarea")
                .prop("name", "target_allowlist")
                .prop("label", "目标白名单")
                .prop("rows", 2)
                .prop("placeholder", "10.0.0.12:3389, nas.local:22")
                .prop("hint", "host 或 host:port，逗号或换行分隔；由客户端在转发前强制执行，对服务端直连目标不生效"),
            half(
                Node::new("number")
                    .prop("name", "max_streams")
                    .prop("label", "并发流上限")
                    .prop("min", 0)
                    .prop("max", 65_535)
                    .prop("hint", "0 = 沿用全局值"),
            ),
            Node::new("checkbox")
                .prop("name", "commands_disabled")
                .prop("label", "禁止命令下发")
                .prop("hint", "开启后管理面拒绝对该客户端下发命令；默认关闭"),
        ])
        .on(
            "submit",
            json!({
                "actions": [
                    {
                        "type": "request",
                        "props": {
                            "api": {
                                "method": "PUT",
                                "url": ctx.url("/api/clients/${record.id}/policy"),
                                // 整体替换语义：必须全量上送。事件模式的 `values` 只含
                                // 用户动过的字段，没动的回退到 dataExp 初值，否则「只点
                                // 保存」会把所有名单与接入方式一起清空。
                                "data": "${ {allowed_carriers: values.allowed_carriers === undefined ? allowed_carriers : values.allowed_carriers, allowed_kinds: values.allowed_kinds === undefined ? allowed_kinds : values.allowed_kinds, ip_allowlist: values.ip_allowlist === undefined ? ip_allowlist : values.ip_allowlist, target_allowlist: values.target_allowlist === undefined ? target_allowlist : values.target_allowlist, max_streams: values.max_streams === undefined ? max_streams : values.max_streams, commands_disabled: values.commands_disabled === undefined ? commands_disabled : values.commands_disabled} }",
                            },
                            "messages": { "success": "策略已保存" },
                        },
                    },
                    // 本抽屉叠在「管理」抽屉上面：保存后两层一起关
                    dismiss_layers(2),
                ],
            }),
        )
}

/// 「命令」入口：先取历史再打开命令弹窗（历史随弹窗作用域带入，提交后原地刷新）
fn command_chain(ctx: &UiCtx) -> Value {
    json!([
        {
            "type": "request",
            "props": {
                "api": {
                    "method": "GET",
                    "url": ctx.url("/api/clients/${record.id}/commands"),
                },
                "assign": "history",
                "silent": true,
            },
        },
        command_action(ctx),
    ])
}

/// 命令弹窗：argv 输入（本地引号分词）+ 内置快捷命令 + 本次结果 + 历史
///
/// 提交后按 `pollSteps`（305 × 1s，覆盖服务端最长超时 300s + 看门狗宽限 5s）
/// 轮询 `GET /api/commands/{id}` 直到终态；`command` / `issued` / `history` 都预声明在
/// 图层数据域里，`request.assign` 写回同一作用域后界面响应式更新。
fn command_action(ctx: &UiCtx) -> Value {
    dialog_w(
        "下发命令",
        820,
        json!({
            "record": "${record}",
            "history": "${history}",
            "issued": null,
            "command": null,
            "pollSteps": (0..305u32).collect::<Vec<u32>>(),
        }),
        vec![
            Node::new("alert")
                .prop("type", "warning")
                .prop("variant", "tonal")
                .prop("density", "compact")
                .prop(
                    "text",
                    "${'当前不可下发：' + (record.command_block_reason || 'unknown')}",
                )
                .visible_on("${!record.command_ready}"),
            command_form(ctx),
            Node::new("divider"),
            Node::new("text")
                .prop("text", "快捷操作（均需二次确认）")
                .prop("size", "small")
                .prop("color", "secondary"),
            tile_actions(vec![
                tile_button(
                    "重启客户端",
                    quick_command_chain(
                        ctx,
                        &["@restart"],
                        "重启客户端？",
                        "将向该客户端下发 @restart：frlc 重新执行自身并重连，期间该客户端的隧道短暂中断。",
                        "重启客户端",
                        "warning",
                    ),
                ),
                tile_button(
                    "重启主机",
                    quick_command_chain(
                        ctx,
                        &["@reboot"],
                        "重启主机？",
                        "将向该客户端所在主机下发 @reboot：整机立即重启，该主机上所有服务中断；\
                         需要 frlc 以足够权限运行，权限不足会回 failed{permission_denied}。",
                        "重启主机",
                        "error",
                    ),
                )
                .prop("color", "error"),
            ]),
            command_result_panel(),
            command_history_panel(),
        ],
        vec![
            Node::new("button")
                .prop("text", "关闭")
                .prop("variant", "outlined")
                .on("click", json!({ "actions": [dismiss()] })),
        ],
    )
}

fn command_form(ctx: &UiCtx) -> Node {
    Node::new("form")
        .prop("submitMode", "event")
        .prop("actionsAlign", "end")
        .body([
            Node::new("textarea")
                .prop("name", "argv_text")
                .prop("label", "命令")
                .prop("rows", 2)
                .prop("placeholder", "echo hello")
                .prop(
                    "hint",
                    "按空白分词，支持单/双引号与反斜杠转义；不执行 shell，直接 exec argv",
                ),
            half(
                Node::new("number")
                    .prop("name", "timeout_ms")
                    .prop("label", "超时（毫秒）")
                    .prop("min", 1)
                    .prop("max", 300_000)
                    .prop("defaultValue", 30_000)
                    .prop("hint", "缺省 30000；合法 1..=300000，客户端可能按本地上限再收紧"),
            ),
        ])
        .content(
            "actions",
            [Node::new("button")
                .prop("text", "下发命令")
                .prop("color", "primary")
                .action(json!({ "type": "submit" }))],
        )
        .on(
            "submit",
            json!({
                "actions": submit_and_poll(
                    ctx,
                    json!("${ { argv: splitArgv(values.argv_text || ''), timeout_ms: values.timeout_ms } }"),
                ),
            }),
        )
}

fn submit_and_poll(ctx: &UiCtx, data: Value) -> Vec<Value> {
    let mut actions = vec![json!({
        "type": "request",
        "props": {
            "api": {
                "method": "POST",
                "url": ctx.url("/api/clients/${record.id}/commands"),
                "data": data,
            },
            "assign": "issued",
            "messages": { "success": "命令已下发" },
        },
    })];
    actions.extend(poll_actions(ctx));
    actions
}

/// 轮询 `GET /api/commands/{id}` 到终态，再刷新历史列表
fn poll_actions(ctx: &UiCtx) -> Vec<Value> {
    vec![
        json!({
            "type": "request",
            "props": {
                "api": { "method": "GET", "url": ctx.url("/api/commands/${issued.id}") },
                "assign": "command",
                "silent": true,
            },
        }),
        json!({
            "type": "forEach",
            "props": {
                "data": "${pollSteps}",
                "actions": [{
                    "type": "condition",
                    "props": {
                        "when": concat!(
                            "${!command || (command.status !== 'ok' && command.status !== 'failed'",
                            " && command.status !== 'rejected' && command.status !== 'timeout'",
                            " && command.status !== 'lost')}",
                        ),
                        "actions": [
                            { "type": "wait", "props": { "duration": 1000 } },
                            {
                                "type": "request",
                                "props": {
                                    "api": {
                                        "method": "GET",
                                        "url": ctx.url("/api/commands/${issued.id}"),
                                    },
                                    "assign": "command",
                                    "silent": true,
                                },
                            },
                        ],
                    },
                }],
            },
        }),
        json!({
            "type": "request",
            "props": {
                "api": {
                    "method": "GET",
                    "url": ctx.url("/api/clients/${record.id}/commands"),
                },
                "assign": "history",
                "silent": true,
            },
        }),
    ]
}

fn quick_command_chain(
    ctx: &UiCtx,
    argv: &[&str],
    title: &str,
    content: &str,
    confirm_text: &str,
    color: &str,
) -> Value {
    let mut actions = vec![confirm(title, content, confirm_text, color)];
    actions.extend(submit_and_poll(ctx, json!({ "argv": argv })));
    json!(actions)
}

fn command_status_mapping() -> Value {
    json!({
        "ok": { "text": "成功", "color": "success" },
        "failed": { "text": "失败", "color": "error" },
        "rejected": { "text": "已拒绝", "color": "warning" },
        "timeout": { "text": "超时", "color": "warning" },
        // lost 固定文案且颜色区别于 failed（error）
        "lost": { "text": "结果未知，未重试", "color": "secondary" },
        "sent": { "text": "已下发", "color": "info" },
        "running": { "text": "执行中", "color": "info" }
    })
}

fn command_status_text(expr: &str) -> String {
    format!(
        concat!(
            "${{",
            "{e}.status === 'ok' ? '成功' : ",
            "{e}.status === 'failed' ? '失败' : ",
            "{e}.status === 'rejected' ? '已拒绝' : ",
            "{e}.status === 'timeout' ? '超时' : ",
            "{e}.status === 'lost' ? '结果未知，未重试' : ",
            "{e}.status === 'running' ? '执行中' : ",
            "{e}.status === 'sent' ? '已下发' : ",
            "({e}.status || '-')",
            "}}"
        ),
        e = expr
    )
}

fn command_result_panel() -> Node {
    Node::new("card")
        .prop("title", "本次结果")
        .visible_on("${command}")
        .body([
            property(json!([
                { "key": "status", "label": "状态", "content": command_status_text("command") },
                { "key": "reason", "label": "原因", "content": "${command && command.reason ? command.reason : '-'}" },
                { "key": "exit", "label": "退出码", "content": "${command && (command.exit_code !== null && command.exit_code !== undefined) ? command.exit_code : (command && command.signal ? '信号 ' + command.signal : '-')}" },
                { "key": "duration", "label": "耗时", "content": "${command && (command.duration_ms !== null && command.duration_ms !== undefined) ? command.duration_ms + ' ms' : '-'}" },
                { "key": "truncated", "label": "输出截断", "content": "${command && command.truncated ? '是（省略 ' + command.omitted_bytes + ' 字节）' : '否'}" },
                { "key": "late", "label": "迟到改判", "content": "${command && command.late ? '是' : '否'}" },
            ])),
            Node::new("text")
                .prop("text", "标准输出")
                .prop("size", "small")
                .prop("color", "secondary")
                .visible_on("${command && command.stdout}"),
            code_block("${command && command.stdout ? command.stdout : ''}")
                .visible_on("${command && command.stdout}"),
            Node::new("text")
                .prop("text", "标准错误")
                .prop("size", "small")
                .prop("color", "secondary")
                .visible_on("${command && command.stderr}"),
            code_block("${command && command.stderr ? command.stderr : ''}")
                .visible_on("${command && command.stderr}"),
        ])
}

fn command_history_panel() -> Node {
    let columns = json!([
        {
            "key": "id",
            "label": "ID",
            "width": 56,
            "body": mono("${'#' + record.id}"),
        },
        {
            "key": "argv",
            "label": "命令",
            "body": clip_mono("${ARRAY_JOIN(record.argv, ' ')}", 220),
        },
        {
            "key": "status",
            "label": "状态",
            "width": 132,
            "body": status("${record.status}", command_status_mapping()),
        },
        {
            "key": "reason",
            "label": "原因",
            "width": 110,
            "body": clip("${record.reason || '-'}", 100),
        },
        {
            "key": "exit_code",
            "label": "退出码",
            "width": 76,
            "align": "end",
            "body": text("${record.exit_code === null || record.exit_code === undefined ? (record.signal ? '信号 ' + record.signal : '-') : record.exit_code}").build(),
        },
        {
            "key": "duration_ms",
            "label": "耗时",
            "width": 84,
            "align": "end",
            "body": text("${record.duration_ms === null || record.duration_ms === undefined ? '-' : record.duration_ms + ' ms'}").build(),
        },
        {
            "key": "truncated",
            "label": "截断",
            "width": 150,
            "body": text("${record.truncated ? '已截断（省略 ' + record.omitted_bytes + ' 字节）' : '-'}").build(),
        },
    ]);
    Node::new("card")
        .prop("title", "历史命令")
        .body([Node::new("table")
            .prop("columns", columns)
            .prop("density", "compact")
            .prop("pagination", false)
            .prop("emptyText", "还没有命令记录")
            .prop("rowKey", "id")
            .data_exp_items("${history && history.items ? history.items : []}")])
}

/// 该客户端的隧道：「隧道」列数量点击打开的抽屉，也是修改隧道名称的入口
///
/// `/api/tunnels` 没有 client_id 过滤参数（本轮拍板不加）：抽屉里给全量列表，用表格的
/// 初始筛选（`props.data`）把「客户端」预填成这台机器——与表头筛选是同一个内核能力，
/// 不需要新接口；清空该字段就能看全部。
fn detail_action(ctx: &UiCtx) -> Value {
    const TABLE_ID: &str = "clients-detail-tunnels-table";
    let columns = json!([
        {
            "key": "name",
            "label": "隧道",
            "width": 170,
            // 表头放大镜：隧道名包含（1.9.5 修复了抽屉内带筛选列 Esc 失效的问题）
            "searchable": search_panel(vec![search_field("name", "隧道名包含")]),
            "body": stack_w(vec![
                clip("${record.name}", 154),
                clip_muted_if("${record.target}", 154, "${record.target}"),
            ], 154),
        },
        {
            "key": "kind",
            "label": "协议",
            "width": 64,
            "filterable": true,
            "mapping": { "tcp": "TCP", "udp": "UDP", "sni": "SNI" },
        },
        {
            "key": "public_addr",
            "label": "公网地址",
            "width": 150,
            "body": clip_mono("${record.public_addr}", 134),
        },
        {
            "key": "state",
            "label": "状态",
            "width": 100,
            "filterable": true,
            "mapping": { "running": "运行中", "stopped": "已停止", "error": "错误", "disabled": "已禁用" },
            "body": status("${record.state}", json!({
                "running": { "text": "运行中", "color": "success" },
                "stopped": { "text": "已停止", "color": "secondary" },
                "error": { "text": "错误", "color": "error" },
                "disabled": { "text": "已禁用", "color": "warning" }
            })),
        },
    ]);
    drawer_w(
        "客户端隧道",
        760,
        json!({ "record": "${record}" }),
        vec![
            Node::new("card")
                .prop(
                    "title",
                    "${record.local ? '服务端自身' : record.name} 的隧道",
                )
                .body([query_table(
                    columns,
                    Some("还没有任何隧道"),
                    vec![reload_button(TABLE_ID)],
                )
                // 只看这台机器名下的隧道：`/api/tunnels` 没有 client_id 查询参数（拍板不加），
                // 在数据源响应适配里按 `record.id` 过滤（`WHERE` 内置表达式）。source 挂表格
                // 自身，手动刷新走节点 `id` 的 `reload` 指令（不自刷新）。
                .source_with(json!({
                    "url": ctx.url("/api/tunnels"),
                    "responseAdaptor": "${WHERE(data, 'client_id', record.id)}",
                }))
                .id(TABLE_ID)
                .prop("rowKey", "id")
                .prop("density", "compact")
                .test_id("clients-detail-tunnels")]),
        ],
        vec![],
    )
}

/// 接入码弹窗：`layers` 是完成后要关掉的图层层数
///
/// 新建流程里它叠在新建弹窗上面（2 层），行按钮「重新签发」只有它自己（1 层）。
fn invite_dialog(title: &str, client_expr: &str, layers: usize) -> Value {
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
                .on("click", json!({ "actions": [dismiss_layers(layers)] })),
            copy_invite_button(),
        ],
    )
}

/// 接入码内容块：靠作用域里的 `${code}` / `${hint}` / `${client}`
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

    /// 表格节点：`body[0]` 就是表格（不再套 card，避免多画一圈边框）
    fn table_node(schema: &Value) -> &Value {
        &schema["body"][0]
    }

    fn row_buttons(schema: &Value) -> Vec<Value> {
        table_node(schema)["content"]["rowActions"][0]["body"]
            .as_array()
            .expect("表格 rowActions 里有一排按钮")
            .iter()
            .map(|node| {
                if node["type"] == "tooltip" {
                    node["content"]["body"][0].clone()
                } else {
                    node.clone()
                }
            })
            .collect()
    }

    fn chain(button: &Value) -> Vec<Value> {
        button["onEvent"]["click"]["actions"]
            .as_array()
            .unwrap_or_else(|| panic!("按钮没有动作链：{}", button["props"]["text"]))
            .clone()
    }

    /// 新建按钮：表格工具栏里文案为「新建客户端」的那个（前面只有「刷新」）
    fn create_button(schema: &Value) -> &Value {
        assert!(
            schema["content"].get("actions").is_none(),
            "页头没有动作：新建已移进表格工具栏"
        );
        table_node(schema)["content"]["toolbar"]
            .as_array()
            .expect("表格有工具栏")
            .iter()
            .find(|node| node["props"]["text"] == "新建客户端")
            .expect("工具栏里有「新建客户端」")
    }

    /// 新建表单：新建弹窗 body 里的第一个节点
    fn create_form(schema: &Value) -> Value {
        chain(create_button(schema))[0]["content"]["body"][0].clone()
    }

    /// 「管理」抽屉里的操作按钮（按文案找）
    fn manage_button(schema: &Value, label: &str) -> Value {
        // 行内「管理」按钮（「命令」在它前面）
        let manage_row = row_buttons(schema)
            .into_iter()
            .find(|button| button["props"]["text"] == "管理")
            .expect("行内应有「管理」按钮");
        let manage = &chain(&manage_row)[0];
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

    /// 列定义（按 key 找）
    fn column<'a>(schema: &'a Value, key: &str) -> &'a Value {
        table_node(schema)["props"]["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["key"] == key)
            .unwrap_or_else(|| panic!("缺列 {key}"))
    }

    #[test]
    fn create_is_a_dialog_and_stacks_the_invite_above_it() {
        let schema = schema();
        let button = create_button(&schema);
        assert_eq!(button["props"]["text"], "新建客户端");
        let chain = chain(button);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0]["type"], "dialog");
        // 判重清单随弹窗作用域带进表单
        assert_eq!(chain[0]["props"]["data"]["taken"], "${names}");

        let form = create_form(&schema);
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["submitMode"], "event");
        let submit = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        assert_eq!(submit[0]["type"], "request");
        assert_eq!(submit[0]["props"]["api"]["method"], "POST");
        assert_eq!(submit[0]["props"]["api"]["url"], "/api/clients");
        // 提交事件的作用域里只有 `values`
        assert_eq!(submit[0]["props"]["api"]["data"], "${values}");
        assert_eq!(submit[0]["props"]["assign"], "issued");
        // 创建成功后叠开接入码弹窗
        assert_eq!(submit[1]["type"], "dialog");
        // 新建表单本身在弹窗图层里，不再有页内折叠卡
        assert!(
            schema["body"]
                .as_array()
                .unwrap()
                .iter()
                .all(|node| node["type"] != "collapse")
        );
    }

    /// 时效字段：首次接入时限 / 凭据有效期，缺省 0 = 不限
    #[test]
    fn create_form_has_the_legacy_ttl_fields() {
        let schema = schema();
        let form = create_form(&schema);
        let names: Vec<&str> = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["props"]["name"].as_str())
            .collect();
        for required in ["name", "enroll_ttl_hours", "token_ttl_days", "remark"] {
            assert!(
                names.contains(&required),
                "新建表单缺字段 {required}：{names:?}"
            );
        }
        let enroll = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "enroll_ttl_hours")
            .unwrap();
        assert_eq!(enroll["props"]["defaultValue"], 0);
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

    /// 筛选全在表头弹窗里：名称列搜索面板 + 状态漏斗 + IP 列文本筛选；工具栏两个按钮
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
        assert!(
            schema["source"].get("autoRefresh").is_none(),
            "列表不自刷新"
        );
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        // 工具栏 = 刷新 + 新建（不再放统计摘要）
        assert_eq!(toolbar.len(), 2, "工具栏 = 刷新 + 新建");
        assert_eq!(toolbar[0]["action"]["type"], "refreshPage");
        assert_eq!(toolbar[1]["props"]["text"], "新建客户端");

        let columns = table["props"]["columns"].as_array().unwrap();
        let by_key = |key: &str| columns.iter().find(|c| c["key"] == key).unwrap();
        assert_eq!(by_key("status")["filterable"], true);
        // 搜索框的字段名必须是行字段（`keywords` 在本地模式下会被当成不存在的列）
        let panel = serde_json::to_string(&by_key("name")["searchable"]).unwrap();
        assert!(panel.contains("\"name\":\"name\""), "{panel}");
        assert!(panel.contains("\"name\":\"remark\""), "{panel}");
        assert!(
            !panel.contains("keywords"),
            "本地模式下 keywords 会筛掉所有行"
        );
        assert_eq!(
            by_key("last_peer")["searchable"]["body"][0]["props"]["name"],
            "last_peer"
        );
    }

    /// 行内只剩「命令」与「管理」；「隧道」与「改名」入口在列里，其余动作在「管理」抽屉里
    #[test]
    fn row_actions_are_two_buttons_and_the_rest_live_in_the_manage_drawer() {
        let schema = schema();
        let buttons = row_buttons(&schema);
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["命令", "命令", "管理"]);
        for button in &buttons {
            if button["props"]["disabled"] == true {
                continue; // 不可用态按钮静态置灰，不挂动作
            }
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
        }

        let manage = &chain(&buttons[2])[0];
        assert_eq!(manage["type"], "drawer");
        let text = serde_json::to_string(manage).unwrap();
        // 「编辑」已提到名称列，管理抽屉里不再有它
        for label in ["策略", "重新签发", "踢下线", "停用", "启用", "删除"] {
            assert!(
                text.contains(&format!("\"text\":\"{label}\"")),
                "管理抽屉缺「{label}」"
            );
        }
        assert!(!text.contains("\"text\":\"编辑\""), "编辑不该在管理抽屉里");
        // 操作区对内置归属整体隐藏，并给出原因
        let actions_row = manage["content"]["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["type"] == "flex")
            .expect("管理抽屉里有一排操作按钮");
        assert_eq!(actions_row["visibleOn"], "${!record.local}");
        // 踢下线只对在线的机器出现；停用 / 启用互斥
        assert_eq!(
            manage_button(&schema, "踢下线")["visibleOn"],
            "${record.online}"
        );
        assert_eq!(
            manage_button(&schema, "停用")["visibleOn"],
            "${record.enabled}"
        );
        assert_eq!(
            manage_button(&schema, "启用")["visibleOn"],
            "${!record.enabled}"
        );
    }

    /// 列单元格动作链（onEvent.click.actions[index]）
    ///
    /// 「隧道」列的 body 就是按钮；「名称」列的按钮在 stack_w 的第一个子节点里。
    fn cell_action<'a>(schema: &'a Value, key: &str, index: usize) -> &'a Value {
        let col = column(schema, key);
        let node = if col["body"]["type"] == "button" {
            &col["body"]
        } else {
            &col["body"]["body"][0]
        };
        &node["onEvent"]["click"]["actions"][index]
    }

    /// 「隧道」列：数量即入口，点击弹出该客户端名下的隧道（操作列的「隧道」按钮已取消）
    #[test]
    fn tunnels_count_opens_the_clients_tunnel_drawer() {
        let schema = schema();
        let body = &column(&schema, "tunnels")["body"];
        assert_eq!(body["type"], "button");
        assert_eq!(body["testId"], "clients-tunnels");
        assert!(
            body["props"]["text"]
                .as_str()
                .unwrap()
                .contains("record.tunnels | number"),
            "按钮文案是隧道数量：{}",
            body["props"]["text"]
        );
        // 动作必须走 onEvent 链（节点级 action 打开的图层 Esc 关不掉，浏览器实测）
        assert!(
            body.get("action").is_none(),
            "节点级 action 不入 overlay 栈"
        );
        let drawer = cell_action(&schema, "tunnels", 0);
        assert_eq!(drawer["type"], "drawer");
        let card = &drawer["content"]["body"][0];
        let table = &card["body"][0];
        assert_eq!(table["source"]["url"], "/api/tunnels");
    }

    /// 名称列：普通客户端点击名称弹出改名弹窗（单层收尾）；内置归属是纯文本
    #[test]
    fn name_cell_opens_the_edit_dialog_for_non_local_clients() {
        let schema = schema();
        let items = column(&schema, "name")["body"]["body"]
            .as_array()
            .expect("名称列是上下两行");
        let button = &items[0];
        assert_eq!(button["type"], "button");
        assert_eq!(button["testId"], "clients-name-edit");
        assert_eq!(button["visibleOn"], "${!record.local}");
        assert_eq!(button["props"]["text"], "${record.name}");
        // 内置归属：纯文本，不可点
        let plain = &items[1];
        assert_eq!(plain["type"], "text");
        assert_eq!(plain["props"]["text"], "服务端自身");
        assert_eq!(plain["visibleOn"], "${record.local}");

        let dialog = cell_action(&schema, "name", 0);
        assert_eq!(dialog["type"], "dialog");
        assert_eq!(dialog["props"]["data"]["original"], "${record.name}");
        let form = &dialog["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/clients/${record.id}");
        assert_eq!(form["data"], "${record}");
        let names: Vec<&str> = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["props"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["name", "remark"], "只改名称与备注");
        // 从名称列直接打开：单层收尾（close + refreshPage）
        let closing = form["props"]["onSuccess"][0]["props"]["actions"]
            .as_array()
            .unwrap();
        assert_eq!(closing.len(), 2);
        assert_eq!(closing[0]["type"], "close");
        assert_eq!(closing[1]["type"], "refreshPage");
    }

    /// 问题 2 的回归锚：重新签发必须先确认，不能点了就换码
    #[test]
    fn reissue_requires_confirmation_before_rotating() {
        let chain = chain(&manage_button(&schema(), "重新签发"));
        assert_eq!(chain[0]["type"], "confirm");
        assert_eq!(chain[0]["props"]["color"], "warning");
        assert!(
            chain[0]["props"]["content"]
                .as_str()
                .unwrap()
                .contains("无法回看"),
            "确认框要写清「接入码无法回看，签发即轮换」"
        );
        assert_eq!(chain[1]["props"]["api"]["method"], "GET");
        assert_eq!(
            chain[1]["props"]["api"]["url"],
            "/api/clients/${record.id}/enroll"
        );
        assert_eq!(chain[1]["props"]["assign"], "issued");
        assert_eq!(chain[2]["type"], "dialog");
    }

    /// 踢下线：确认 → POST kick → 关「管理」抽屉并刷新
    #[test]
    fn kick_is_confirmed_and_hits_the_kick_endpoint() {
        let chain = chain(&manage_button(&schema(), "踢下线"));
        assert_eq!(chain[0]["type"], "confirm");
        assert_eq!(chain[1]["props"]["api"]["method"], "POST");
        assert_eq!(
            chain[1]["props"]["api"]["url"],
            "/api/clients/${record.id}/kick"
        );
        assert_eq!(chain[2]["type"], "parallel");
    }

    #[test]
    fn mutations_hit_rest_and_refresh_afterwards() {
        let schema = schema();
        // 删除：先确认再请求，最后关抽屉 + 整页刷新（列表只有一个数据源）
        let delete = chain(&manage_button(&schema, "删除"));
        assert_eq!(delete[0]["type"], "confirm");
        assert_eq!(delete[0]["props"]["color"], "error");
        assert_eq!(delete[1]["props"]["api"]["method"], "DELETE");
        assert_eq!(
            delete[1]["props"]["api"]["url"],
            "/api/clients/${record.id}"
        );
        assert_eq!(delete[2]["type"], "parallel");
        // 停用也要确认（会踢掉在线会话）
        let disable = chain(&manage_button(&schema, "停用"));
        assert_eq!(disable[0]["type"], "confirm");
        assert_eq!(disable[1]["props"]["api"]["data"]["enabled"], false);
    }

    /// 单机策略：全量上送（PUT 是整体替换语义，只发 dirty 会静默清空名单）
    #[test]
    fn policy_form_submits_all_fields_via_event_mode() {
        let action = &chain(&manage_button(&schema(), "策略"))[0];
        assert_eq!(action["type"], "drawer");
        let card = &action["content"]["body"][0];
        // 初值来自行数据（不再挂异步 source：表单 setup 早于响应会把空值写死）
        assert!(card.get("source").is_none());
        let form = &card["body"][0];
        // 初值走 dataExp（Form 的 data 快照会被 setup 时机写死为空）
        assert!(
            form["data"].is_null(),
            "策略表单不要用 data：{}",
            form["data"]
        );
        let exp = form["dataExp"].as_object().expect("初值在 dataExp 里");
        for key in [
            "allowed_carriers",
            "allowed_kinds",
            "ip_allowlist",
            "target_allowlist",
            "max_streams",
            "commands_disabled",
        ] {
            assert!(
                exp[key]
                    .as_str()
                    .is_some_and(|text| text.contains("record.policy")),
                "dataExp 缺 {key}：{exp:?}"
            );
        }
        assert!(form["props"].get("initialValues").is_none());
        assert_eq!(form["props"]["submitMode"], "event");
        let names: Vec<&str> = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["props"]["name"].as_str())
            .collect();
        for required in [
            "allowed_carriers",
            "allowed_kinds",
            "ip_allowlist",
            "target_allowlist",
            "max_streams",
            "commands_disabled",
        ] {
            assert!(
                names.contains(&required),
                "策略表单缺 {required}：{names:?}"
            );
        }
        let submit_chain = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        let submit = &submit_chain[0];
        assert_eq!(submit["props"]["api"]["method"], "PUT");
        assert_eq!(
            submit["props"]["api"]["url"],
            "/api/clients/${record.id}/policy"
        );
        // 全量上送：没动过的字段回退到 dataExp 初值（只发 dirty 会把名单清空）
        let data = submit["props"]["api"]["data"].as_str().unwrap();
        for key in [
            "allowed_carriers",
            "allowed_kinds",
            "ip_allowlist",
            "target_allowlist",
            "max_streams",
            "commands_disabled",
        ] {
            assert!(data.contains(key), "全量上送缺 {key}：{data}");
        }
        assert!(data.contains("values."), "事件模式要读 values：{data}");
        // 收尾：关两层（策略抽屉 + 管理抽屉）+ 刷新
        let closing = &submit_chain[1];
        assert_eq!(closing["type"], "parallel");
        assert_eq!(closing["props"]["actions"].as_array().unwrap().len(), 3);
        // 保存策略 / 取消放图层页脚（不在表单 content.actions 里）
        assert!(form["content"].get("actions").is_none());
        let footer = action["content"]["footer"].as_array().unwrap();
        assert_eq!(footer.len(), 2);
        assert_eq!(footer[0]["props"]["text"], "取消");
        assert_eq!(footer[0]["action"]["type"], "close");
        assert_eq!(footer[1]["props"]["text"], "保存策略");
        assert_eq!(footer[1]["action"]["type"], "submit");
    }

    /// 隧道抽屉：表格自身取数 + 响应适配按客户端过滤 + 工具栏手动刷新
    /// （`/api/tunnels` 没有 client_id 查询参数，本轮拍板不加）
    #[test]
    fn detail_drawer_prefills_the_client_filter_instead_of_a_query_param() {
        // 入口在「隧道」列的数量上，不占用操作列
        let schema = schema();
        let action = cell_action(&schema, "tunnels", 0);
        assert_eq!(action["type"], "drawer");
        let card = &action["content"]["body"][0];
        // 抽屉不再自刷新，source 下沉到表格节点以便用 `id` + `reload` 手动刷新
        assert!(card.get("source").is_none());
        let table = &card["body"][0];
        assert_eq!(table["type"], "query-table");
        assert_eq!(table["id"], "clients-detail-tunnels-table");
        assert_eq!(table["source"]["url"], "/api/tunnels");
        assert!(table["source"].get("autoRefresh").is_none());
        // 本地过滤走响应适配里的内置 `WHERE`（`/api/tunnels` 没有 client_id 查询参数）
        assert_eq!(
            table["source"]["responseAdaptor"],
            "${WHERE(data, 'client_id', record.id)}"
        );
        assert!(table.get("dataExp").is_none());
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(toolbar.len(), 1);
        assert_eq!(toolbar[0]["props"]["text"], "刷新");
        assert_eq!(
            toolbar[0]["action"]["props"]["component"],
            "clients-detail-tunnels-table"
        );
        assert_eq!(toolbar[0]["action"]["props"]["command"], "reload");
        // 表头筛选在 1.9.5 修复（抽屉内带筛选列 Esc 失效）后加回：协议 / 状态漏斗 +
        // 隧道名放大镜
        let cols = table["props"]["columns"].as_array().unwrap();
        let by_key = |k: &str| {
            cols.iter()
                .find(|c| c["key"] == k)
                .unwrap_or_else(|| panic!("缺列 {k}"))
        };
        assert_eq!(by_key("kind")["filterable"], true);
        assert_eq!(by_key("state")["filterable"], true);
        assert!(by_key("name")["searchable"].is_object(), "隧道名可搜索");
    }

    #[test]
    fn invite_dialog_shows_code_once_and_can_copy_it() {
        let chain = chain(&manage_button(&schema(), "重新签发"));
        let dialog = &chain[2];
        assert_eq!(dialog["type"], "dialog");
        // 接入码由动作作用域带进图层，不在 Schema 里留字面量
        assert_eq!(dialog["props"]["data"]["code"], "${issued.invite}");
        let text = serde_json::to_string(&dialog["content"]["body"]).unwrap();
        assert!(text.contains("${code}"), "弹窗要展示接入码本身");
        let footer = dialog["content"]["footer"].as_array().unwrap();
        assert_eq!(footer[1]["action"]["type"], "copy");
        assert_eq!(footer[1]["action"]["props"]["text"], "${code}");
        // 它叠在「管理」抽屉上面：完成后关两层
        let finish = &footer[0]["onEvent"]["click"]["actions"][0];
        assert_eq!(finish["type"], "parallel");
        let actions = finish["props"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3, "2 层关闭 + 刷新");
        assert_eq!(actions[0]["type"], "close");
        assert_eq!(actions[1]["type"], "close");
        assert_eq!(actions[2]["type"], "refreshPage");
    }

    /// 新建场景的接入码弹窗要关两层（新建弹窗 + 接入码弹窗）
    #[test]
    fn invite_dialog_from_create_flow_closes_both_layers() {
        let schema = schema();
        let form = create_form(&schema);
        let submit = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        let dialog = &submit[1];
        let finish = &dialog["content"]["footer"][0]["onEvent"]["click"]["actions"][0];
        assert_eq!(finish["type"], "parallel");
        let actions = finish["props"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3, "2 层关闭 + 刷新");
        assert_eq!(actions[0]["type"], "close");
        assert_eq!(actions[1]["type"], "close");
        assert_eq!(actions[2]["type"], "refreshPage");
    }

    /// 命令入口：按 command_ready 置灰并用 command_block_reason 说明；弹窗含 argv 分词、
    /// 两条二次确认快捷命令、轮询到终态与历史（lost 固定文案区别于 failed）
    #[test]
    fn command_entry_and_dialog_cover_polling_builtins_and_history() {
        let schema = schema();
        let row = &table_node(&schema)["content"]["rowActions"][0]["body"];
        let ready_tip = &row[0];
        assert_eq!(ready_tip["type"], "tooltip");
        let button = &ready_tip["content"]["body"][0];
        assert_eq!(button["testId"], "clients-command");
        assert_eq!(button["visibleOn"], "${record.command_ready}");

        let blocked_tip = &row[1];
        assert_eq!(blocked_tip["type"], "tooltip");
        assert_eq!(blocked_tip["visibleOn"], "${!record.command_ready}");
        let tip = blocked_tip["props"]["text"].as_str().unwrap();
        for reason in [
            "server_disabled",
            "policy_disabled",
            "offline",
            "no_secure_session",
            "no_capability",
            "busy",
        ] {
            assert!(tip.contains(reason), "tooltip 缺原因 {reason}: {tip}");
        }
        let blocked = &blocked_tip["content"]["body"][0];
        assert_eq!(blocked["testId"], "clients-command-blocked");
        assert_eq!(blocked["props"]["disabled"], true);

        let chain = chain(button);
        assert_eq!(chain[0]["type"], "request");
        assert_eq!(
            chain[0]["props"]["api"]["url"],
            "/api/clients/${record.id}/commands"
        );
        let dialog = &chain[1];
        assert_eq!(dialog["type"], "dialog");
        let data = &dialog["props"]["data"];
        assert_eq!(data["issued"], Value::Null);
        assert_eq!(data["command"], Value::Null);
        assert_eq!(
            data["pollSteps"].as_array().unwrap().len(),
            305,
            "轮询 305 × 1s 覆盖 300s 超时 + 5s 看门狗宽限"
        );

        let body = dialog["content"]["body"].as_array().unwrap();
        let form = body
            .iter()
            .find(|node| node["type"] == "form")
            .expect("命令弹窗有表单");
        let submit = form["onEvent"]["submit"]["actions"].as_array().unwrap();
        assert_eq!(submit[0]["props"]["api"]["method"], "POST");
        assert_eq!(
            submit[0]["props"]["api"]["url"],
            "/api/clients/${record.id}/commands"
        );
        let data_expr = submit[0]["props"]["api"]["data"].as_str().unwrap();
        assert!(
            data_expr.contains("splitArgv"),
            "argv 必须本地引号分词：{data_expr}"
        );
        // 轮询：GET /api/commands/{id} + forEach + wait + condition 判终态
        assert_eq!(submit[1]["type"], "request");
        assert_eq!(
            submit[1]["props"]["api"]["url"],
            "/api/commands/${issued.id}"
        );
        let poll = &submit[2];
        assert_eq!(poll["type"], "forEach");
        assert_eq!(poll["props"]["data"], "${pollSteps}");
        let cond = &poll["props"]["actions"][0];
        assert_eq!(cond["type"], "condition");
        let when = cond["props"]["when"].as_str().unwrap();
        for terminal in ["'ok'", "'failed'", "'rejected'", "'timeout'", "'lost'"] {
            assert!(when.contains(terminal), "轮询终态缺 {terminal}: {when}");
        }
        assert_eq!(cond["props"]["actions"][0]["type"], "wait");
        assert_eq!(cond["props"]["actions"][1]["type"], "request");

        // 快捷命令：先二次确认，再 POST 字面 argv，再轮询
        let buttons: Vec<&Value> = body
            .iter()
            .filter(|node| node["type"] == "flex")
            .flat_map(|node| node["body"].as_array().unwrap())
            .collect();
        for (label, expected) in [("重启客户端", "@restart"), ("重启主机", "@reboot")] {
            let node = buttons
                .iter()
                .find(|node| node["props"]["text"] == label)
                .unwrap_or_else(|| panic!("缺快捷命令 {label}"));
            let actions = node["onEvent"]["click"]["actions"].as_array().unwrap();
            assert_eq!(actions[0]["type"], "confirm");
            assert_eq!(actions[1]["type"], "request");
            assert_eq!(
                actions[1]["props"]["api"]["data"]["argv"],
                json!([expected])
            );
            assert_eq!(actions[2]["type"], "request");
        }

        // 历史表：lost 固定文案且颜色区别于 failed
        let text = serde_json::to_string(&dialog).unwrap();
        assert!(text.contains("结果未知，未重试"));
        assert!(text.contains("已截断"));
        let mapping = command_status_mapping();
        assert_eq!(mapping["lost"]["text"], "结果未知，未重试");
        assert_ne!(mapping["lost"]["color"], mapping["failed"]["color"]);
    }
}
