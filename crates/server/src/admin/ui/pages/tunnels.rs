//! 隧道页：公网端口、目标与来源限制，含增删改。
//!
//! 列的信息量与旧页对齐（归属、公网地址、目标、状态与失败原因、流量与会话、来源限制摘要）；
//! 写操作走同一套 REST（`POST /api/tunnels`、`PATCH|DELETE /api/tunnels/{id}`），不新增接口，
//! 所以两套界面的行为不会分叉。
//!
//! 有一处与旧页不同的取舍：**新建与编辑分开**。旧页的新建是一个六字段大表单、编辑是另一个
//! 抽屉，两者字段并不相同（新建要选客户端与协议，编辑不能改协议与 SNI 主机名）。这里照这个
//! 边界拆成两张表单，而不是硬塞进一张再靠 `disabledOn` 打补丁。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chain_button, chip, clip, clip_mono, clip_muted, clip_muted_if, close, confirm, dialog_w,
    dismiss, dismiss_layers, drawer_w, filter_select, filter_select_of, filter_table, half,
    keyword_field, mono, muted_if, property, row_actions, row_button, stack, stack_w, status,
    table, tile_actions, tile_button,
};

/// 与总览同频：`/api/tunnels` 的 stats 由服务端实时拼装，5s 足够
const REFRESH_MS: u64 = 5_000;
/// 抽屉里最近连接的自刷新周期：与日志页同频
const CONNECTIONS_REFRESH_MS: u64 = 10_000;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "name",
            "label": "隧道",
            "width": 176,
            "body": stack_w(vec![
                clip("${record.name}", 160),
                clip_muted("${tunnelSub(record)}", 160),
                // 定时摘要并进名称列：单开一列会把「流量 / 连接」挤成竖排（16 册 §19.1）
                clip_muted_if("${'定时 ' + scheduleSummary(record)}", 160, "${record.schedule_count > 0}"),
            ], 160),
        },
        {
            "key": "kind",
            "label": "协议",
            "width": 72,
            "mapping": { "tcp": "TCP", "udp": "UDP", "sni": "SNI" },
        },
        {
            "key": "public_addr",
            "label": "公网地址",
            "width": 150,
            "body": clip_mono("${record.public_addr}", 134),
        },
        {
            "key": "target",
            "label": "目标",
            "width": 150,
            "body": clip_mono("${record.target}", 134),
        },
        {
            "key": "state",
            "label": "状态",
            "width": 110,
            "mapping": { "running": "运行中", "stopped": "已停止", "error": "错误", "disabled": "已禁用" },
            "body": stack_w(vec![
                status("${record.state}", json!({
                    "running": { "text": "运行中", "color": "success" },
                    "stopped": { "text": "已停止", "color": "secondary" },
                    "error": { "text": "错误", "color": "error" },
                    "disabled": { "text": "已禁用", "color": "warning" }
                })),
                clip_muted_if("${tunnelHint(record)}", 96, "${tunnelHint(record)}"),
            ], 96),
        },
        {
            "key": "stats",
            "label": "流量 / 连接",
            "width": 150,
            "body": stack_w(vec![
                clip("${trafficPair(record)}", 134),
                clip_muted("${connSummary(record)}", 134),
                clip_muted_if("${dropSummary(record)}", 134, "${dropSummary(record)}"),
            ], 134),
        },
        {
            "key": "policy",
            "label": "来源限制",
            "width": 150,
            // 规则摘要常常比列宽长：截断 + 悬停看全文
            "body": Node::new("tooltip")
                .prop("text", "${tunnelPolicy(record) || '不限'}")
                .prop("maxWidth", 360)
                .content("body", [Node::from(clip_mono("${tunnelPolicy(record) || '不限'}", 134))])
                .build(),
        }
    ]);

    Node::new("page")
        .source_with(json!({
            "url": ctx.url("/api/tunnels"),
            "autoRefresh": REFRESH_MS,
        }))
        .body([Node::new("card")
            .prop("title", "隧道列表")
            .prop("subtitle", "${tunnelsSummary(items)}")
            .body([filter_table(
                columns,
                Some("还没有隧道"),
                vec![
                    keyword_field("搜索名称、地址、目标或客户端"),
                    filter_select(
                        "state",
                        "状态",
                        json!([
                            { "label": "运行中", "value": "running" },
                            { "label": "已停止", "value": "stopped" },
                            { "label": "错误", "value": "error" },
                            { "label": "已禁用", "value": "disabled" },
                        ]),
                    ),
                    filter_select(
                        "kind",
                        "协议",
                        json!([
                            { "label": "TCP", "value": "tcp" },
                            { "label": "UDP", "value": "udp" },
                            { "label": "SNI", "value": "sni" },
                        ]),
                    ),
                    filter_select_of(
                        "client_name",
                        "客户端",
                        &ctx.url("/api/clients"),
                        "name",
                        "name",
                    ),
                ],
            )
            .prop("items", "${items}")
            .prop("rowKey", "id")
            .content("rowActions", [row_actions_cell(ctx)])
            .test_id("tunnels-table")])
            .test_id("tunnels-card")])
        // 页头动作：新建是弹窗（所有新增动作一律弹窗，不再用折叠卡内联表单）。
        // 必须挂在 `page` 的 `content.actions` 上——挂在卡片上会落到卡片底部。
        .content("actions", [create_button(ctx)])
        .build()
}

/// 行操作只有两个：「连接」与「管理」
///
/// 上一版七个动作平铺在行内，「操作」列把数据列挤成竖排（16 册 §19.1）。现在与经典页
/// `openTunnelActions` 同构：连接记录进抽屉，其余动作收进「管理」抽屉。
fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        // 最近连接的抽屉（15 册 §5.3）：单隧道视图，正常与拒绝一起看
        row_button("连接", json!([connections_action(ctx)])),
        row_button("管理", json!([manage_action(ctx)])),
    ])
}

/// 「管理」抽屉：键值表（这条隧道是什么）+ 一排操作按钮（能对它做什么）
///
/// 停用是「保留配置、停止监听」，删除是「释放端口、连接中断」，两件事的误点成本差一个量级，
/// 所以停用也要二次确认，但文案写明「配置保留、可再启用」。
fn manage_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "管理隧道",
        520,
        json!({ "record": "${record}" }),
        vec![
            property(json!([
                { "key": "id", "label": "ID", "content": "${'#' + record.id}", "copyable": true },
                {
                    "key": "kind",
                    "label": "协议",
                    "content": "${record.kind === 'sni' ? 'SNI' : (record.kind === 'udp' ? 'UDP' : 'TCP')}"
                },
                {
                    "key": "state",
                    "label": "状态",
                    "content": status("${record.state}", json!({
                        "running": { "text": "运行中", "color": "success" },
                        "stopped": { "text": "已停止", "color": "secondary" },
                        "error": { "text": "错误", "color": "error" },
                        "disabled": { "text": "已禁用", "color": "warning" }
                    }))
                },
                { "key": "public", "label": "公网地址", "content": "${record.public_addr}", "copyable": true },
                { "key": "target", "label": "目标", "content": "${record.target}", "copyable": true },
                { "key": "client", "label": "客户端", "content": "${tunnelSub(record)}", "span": 2 },
                { "key": "traffic", "label": "流量", "content": "${trafficPair(record)}" },
                { "key": "conns", "label": "连接", "content": "${connSummary(record)}" },
                { "key": "drops", "label": "丢弃", "content": "${dropSummary(record) || '-'}", "span": 2 },
                { "key": "policy", "label": "来源限制", "content": "${tunnelPolicy(record) || '不限'}", "span": 2 },
                { "key": "schedule", "label": "定时", "content": "${scheduleSummary(record)}", "span": 2 },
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
                // 定时规则的抽屉（17 册 §8）：列表、新增、编辑都在抽屉里完成
                tile_button(
                    "定时规则",
                    json!([super::tunnel_schedules::drawer_action(ctx)]),
                ),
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

/// 新建入口：页头按钮 → 弹窗表单（所有新增动作一律弹窗）
fn create_button(ctx: &UiCtx) -> Node {
    chain_button("新建隧道", json!([create_dialog(ctx)]))
        .prop("prependIcon", "mdi-plus")
        .test_id("tunnels-create")
}

/// 新建弹窗：表单成功后 `dismiss()` 关弹窗并刷新
///
/// 客户端下拉的选项直接取 `/api/clients`（`items` 支持「选项数组或接口地址」两种写法，
/// 表达式不在其中），字段名 `name` / `id` 用 `itemTitle` / `itemValue` 指过去。
fn create_dialog(ctx: &UiCtx) -> Value {
    // 两列网格 + 常显说明：520 宽时每列只有 240px，说明一律折两行、字段挤成一团
    dialog_w("新建隧道", 720, json!({}), vec![create_form(ctx)], vec![])
}

/// 新建表单：公网端口留空自动分配；SNI / 来源限制 / 限速都在同一张表单里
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
        // 内核拿不到 4xx 的响应体，把三种常见原因写进静态文案（同客户端页）
        .prop(
            "errorMessage",
            "创建失败：客户端不允许该协议、隧道数已达上限、端口越界或 SNI 隧道没填主机名",
        )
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
                vec![public_port_field(), sni_host_field()],
                limit_fields(),
                rule_fields(),
                denied_fields(),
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
/// 协议与 SNI 主机名不在表单里：`PATCH /api/tunnels/{id}` 根本不接受这两个字段
/// （协议变了要重建监听，SNI 是分流键）。与其放一个改不动的输入框，不如不显示。
fn edit_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "编辑隧道",
        600,
        json!({ "record": "${record}" }),
        vec![
            Node::new("form")
                .prop("layout", "grid")
                .prop("columns", 2)
                // 行作用域里的 record 当初始值：走节点级 `data`——内核 Form 对
                // `initialValues` 做**原始值**的 `typeof == 'object'` 检查，字符串表达式会被跳过
                .data(json!("${record}"))
                .prop(
                    "api",
                    json!({
                        "method": "PATCH",
                        "url": ctx.url("/api/tunnels/${record.id}"),
                    }),
                )
                .prop("successMessage", "已保存")
                .prop(
                    "errorMessage",
                    "保存失败：端口不在允许区间、目标非法或来源规则格式不对",
                )
                .prop("actionsAlign", "end")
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
                        vec![sni_readonly_field()],
                        limit_fields(),
                        vec![
                            Node::new("switch")
                                .prop("name", "enabled")
                                .prop("label", "启用（关闭则保留配置、停止监听）")
                                .prop("color", "primary")
                                .prop("hideDetails", "auto"),
                        ],
                        rule_fields(),
                        denied_fields(),
                    ]
                    .concat(),
                )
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
                // 本抽屉叠在「管理」抽屉上面：保存后两层一起关（多关一层无害）
                .prop("onSuccess", json!([dismiss_layers(2)])),
        ],
        vec![],
    )
}

/// 最近连接：单隧道视图的抽屉（15 册 §5.3）
///
/// 请求带 `tunnel_id`（服务端下推给 SQL）、**不带 `stage`**——单隧道视图要同时看到
/// 正常与拒绝，拒绝行由 `result` 三档标签区分，完整原因在结果的副行里。
fn connections_action(ctx: &UiCtx) -> Value {
    drawer_w(
        "最近连接",
        720,
        json!({ "record": "${record}" }),
        vec![
            Node::new("card")
                .prop("title", "最近连接")
                .prop("subtitle", "${record.name} · 入=用户→目标，出=目标→用户")
                .source_with(json!({
                    "url": ctx.url("/api/logs/connections?tunnel_id=${record.id}&limit=200"),
                    "autoRefresh": CONNECTIONS_REFRESH_MS,
                }))
                .body([connections_table()]),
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
            "body": text("${ago(record.started_at)}").build(),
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
            "body": text("${fmtBytes(record.bytes_in)}").build(),
        },
        {
            "key": "bytes_out",
            "label": "出",
            "width": 90,
            "align": "end",
            "body": text("${fmtBytes(record.bytes_out)}").build(),
        },
        {
            "key": "result",
            "label": "结果",
            "width": 220,
            "body": stack(vec![
                chip("${logResultText(record)}", "${logResultColor(record)}"),
                // 拒绝与失败的完整原因（被哪条规则拒、目标为什么断）放副行
                muted_if("${record.error || ''}", "${record.error}"),
            ]),
        },
    ]);
    table(columns, Some("还没有连接记录"))
        .prop("items", "${items}")
        .prop("density", "compact")
}

/// 客户端下拉：只管「挂在哪台客户端下」，本地归属就是服务端自身
fn client_field(ctx: &UiCtx) -> Node {
    Node::new("select")
        .prop("name", "client_id")
        .prop("label", "客户端")
        .prop("required", true)
        // 选项来自接口（响应取 items），itemTitle / itemValue 指到客户端字段上
        .prop("items", ctx.url("/api/clients"))
        .prop("itemTitle", "name")
        .prop("itemValue", "id")
        .prop("hint", "隧道必须挂在客户端下：流量由它送到内网目标")
}

fn kind_field() -> Node {
    half(
        Node::new("select")
            .prop("name", "kind")
            .prop("label", "协议")
            .prop("required", true)
            .prop("defaultValue", "tcp")
            .prop(
                "items",
                json!([
                    { "label": "TCP", "value": "tcp" },
                    { "label": "UDP", "value": "udp" },
                    { "label": "SNI（按域名分流）", "value": "sni" },
                ]),
            )
            .prop("hint", "创建后不可修改，需要换协议请重建隧道"),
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
            .prop("hint", "改动会重建监听，在线连接会中断"),
    )
}

/// SNI 主机名：只有新建时能填，编辑时只读展示
///
/// 新建表单里按协议出现（`visibleOn`），编辑表单里恒显为只读——改不了的值也要让人看见，
/// 否则「这条隧道为什么只对某个域名生效」就无从查起。
fn sni_host_field() -> Node {
    half(
        Node::new("input-text")
            .prop("name", "sni_host")
            .prop("label", "SNI 主机名")
            .prop("placeholder", "wiki.example.com")
            .prop("hint", "按域名分流，仅 SNI 隧道使用")
            .visible_on("${values.kind === 'sni'}")
            // 只在 SNI 下必填：非 SNI 时这个字段是隐藏的，不能拿 required 卡住提交
            .prop(
                "rules",
                json!({
                    "validator": "${values.kind !== 'sni' || !!value}",
                    "messages": { "validator": "SNI 隧道必须填主机名" },
                }),
            ),
    )
}

fn sni_readonly_field() -> Node {
    half(
        Node::new("input-text")
            .prop("name", "sni_host")
            .prop("label", "SNI 主机名")
            .prop("readonly", true)
            .prop("hint", "创建后不可修改，需要变更请重建隧道")
            .visible_on("${record.kind === 'sni'}"),
    )
}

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
        half(
            Node::new("select")
                .prop("name", "proxy_proto")
                .prop("label", "PROXY 协议")
                .prop("defaultValue", "none")
                .prop(
                    "items",
                    json!([
                        { "label": "不注入", "value": "none" },
                        { "label": "v1（文本）", "value": "v1" },
                        { "label": "v2（二进制）", "value": "v2" },
                    ]),
                )
                .prop("hint", "目标监听需开启 proxy_protocol（UDP 不支持）"),
        ),
    ]
}

/// 来源与国家限制：四个文本框，语义由服务端归一化（与 CLI 同一套规则）
fn rule_fields() -> Vec<Node> {
    vec![
        Node::new("textarea")
            .prop("name", "allow_cidrs")
            .prop("label", "允许来源")
            .prop("rows", 1)
            .prop("placeholder", "10.0.0.0/8, 192.168.1.5")
            .prop("hint", "逗号或换行分隔；留空 = 不限"),
        Node::new("textarea")
            .prop("name", "deny_cidrs")
            .prop("label", "拒绝来源")
            .prop("rows", 1)
            .prop("placeholder", "1.2.3.4/32")
            .prop("hint", "优先级高于允许来源"),
        Node::new("textarea")
            .prop("name", "allow_countries")
            .prop("label", "允许国家")
            .prop("rows", 1)
            .prop("placeholder", "CN, HK")
            .prop("hint", "ISO 3166-1 alpha-2，逗号分隔；留空 = 不限"),
        Node::new("textarea")
            .prop("name", "deny_countries")
            .prop("label", "拒绝国家")
            .prop("rows", 1)
            .prop("placeholder", "KP")
            .prop("hint", "需要 GeoIP 库，缺失时服务端会拒绝写入"),
    ]
}

/// 拒绝入表三态（15 册 §5.3）：`-1` 跟随全局 / `1` 总是记录 / `0` 永不记录
///
/// 值是数字（`PATCH /api/tunnels` 按 i64 校验 `-1..=1`）；编辑表单的初值来自
/// `${record.log_denied}`，`/api/tunnels` 已带该字段。缺省「跟随全局」——
/// 升级后行为与开关上线前一致。
fn denied_fields() -> Vec<Node> {
    vec![half(
        Node::new("select")
            .prop("name", "log_denied")
            .prop("label", "拒绝入表")
            .prop("defaultValue", -1)
            .prop(
                "items",
                json!([
                    { "label": "跟随全局", "value": -1 },
                    { "label": "记录", "value": 1 },
                    { "label": "不记录", "value": 0 },
                ]),
            )
            .prop(
                "hint",
                "把被规则拒绝的连接写入连接日志；全局开关在「设置 · 日志与 UDP」，改动最迟 15s 生效",
            ),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 表格节点：`body[0]` 是列表卡片，卡片里第一个子节点是筛选表
    fn table_node(schema: &Value) -> &Value {
        &schema["body"][0]["body"][0]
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

    /// 新建按钮：页头动作（`page.content.actions`）的第一个
    ///
    /// 挂在卡片上会落到卡片底部（上一版就是这样被用户投诉的），所以这条断言守着位置。
    fn create_button(schema: &Value) -> &Value {
        assert!(
            schema["body"][0]["content"].get("actions").is_none(),
            "页头动作不能挂在卡片上：卡片 actions 插槽渲染在卡片底部"
        );
        &schema["content"]["actions"][0]
    }

    fn create_form(schema: &Value) -> Value {
        chain(create_button(schema))[0]["content"]["body"][0].clone()
    }

    /// 「管理」抽屉里的操作按钮（按文案找）
    fn manage_button(schema: &Value, label: &str) -> Value {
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
            "rate_kbps",
            "max_conns",
            "proxy_proto",
            "allow_cidrs",
            "deny_cidrs",
            "allow_countries",
            "deny_countries",
            "log_denied",
        ] {
            assert!(
                names.contains(&required.to_string()),
                "缺字段 {required}：{names:?}"
            );
        }
    }

    /// 拒绝入表下拉：三态、缺省跟随全局（15 册 §5.3）
    #[test]
    fn log_denied_select_is_three_state() {
        let schema = schema();
        let form = create_form(&schema);
        let select = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "log_denied")
            .expect("create form 有 log_denied");
        assert_eq!(select["props"]["defaultValue"], -1);
        let items = select["props"]["items"].as_array().unwrap();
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
        // `items` 只接受「选项数组 / 接口地址」，表达式不在其中——所以这里必须是地址
        assert_eq!(select["props"]["items"], "/api/clients");
        assert_eq!(select["props"]["itemTitle"], "name");
        assert_eq!(select["props"]["itemValue"], "id");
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
        assert_eq!(sni["visibleOn"], "${values.kind === 'sni'}");
    }

    /// 列表自带本地筛选：关键字 + 状态 / 协议 / 客户端（上一版只有表头漏斗，没有搜索框）
    #[test]
    fn list_is_a_filter_table_with_keyword_and_three_selects() {
        let schema = schema();
        let table = table_node(&schema);
        assert_eq!(table["type"], "query-table");
        assert_eq!(table["props"]["items"], "${items}");
        assert_eq!(table["props"]["fillHeight"], false);
        let filter = serde_json::to_string(&table["content"]["filter"]).unwrap();
        for field in ["keywords", "state", "kind", "client_name"] {
            assert!(
                filter.contains(&format!("\"name\":\"{field}\"")),
                "筛选区缺 {field}"
            );
        }
        // 客户端下拉的选项来自接口（表达式不在 `items` 的可选形态里）
        assert!(filter.contains("\"items\":\"/api/clients\""));
    }

    #[test]
    fn edit_drawer_patches_and_never_sends_readonly_kind() {
        let edit = &chain(&manage_button(&schema(), "编辑"))[0];
        assert_eq!(edit["type"], "drawer");
        let form = &edit["content"]["body"][0];
        assert_eq!(form["props"]["api"]["method"], "PATCH");
        assert_eq!(form["props"]["api"]["url"], "/api/tunnels/${record.id}");
        // 初值走节点级 data（内核 Form 的 initialValues 不接受字符串表达式）
        assert_eq!(form["data"], "${record}");
        assert!(form["props"].get("initialValues").is_none());
        // 协议与 SNI 都是创建时定死的：编辑表单里没有 kind，SNI 只读展示
        let names = field_names(form);
        assert!(!names.contains(&"kind".to_string()), "编辑表单不该带协议");
        assert!(names.contains(&"enabled".to_string()), "编辑表单要能启停");
        assert!(
            names.contains(&"log_denied".to_string()),
            "编辑表单要能改拒绝入表"
        );
        // 它叠在「管理」抽屉上面：收尾并发关两层 + 刷新
        let closing = form["props"]["onSuccess"][0]["props"]["actions"]
            .as_array()
            .unwrap();
        assert_eq!(closing.len(), 3);
        assert_eq!(closing[0]["type"], "close");
        assert_eq!(closing[2]["type"], "refreshPage");
    }

    /// 「连接」抽屉：source 带 tunnel_id、不带 stage（15 册 §5.3）
    #[test]
    fn connections_drawer_filters_by_tunnel_only() {
        let schema = schema();
        let connections = &chain(&row_buttons(&schema)[0])[0];
        assert_eq!(connections["type"], "drawer");
        assert_eq!(connections["props"]["data"]["record"], "${record}");
        let card = &connections["content"]["body"][0];
        let source = &card["source"];
        let url = source["url"].as_str().unwrap();
        assert!(
            url.contains("/api/logs/connections?tunnel_id=${record.id}"),
            "{url}"
        );
        assert!(
            !url.contains("stage"),
            "单隧道视图不带 stage，正常与拒绝一起看: {url}"
        );
        assert!(source["autoRefresh"].as_u64().unwrap() > 0, "列表要自刷新");
        // 结果列：chip + 完整原因副行（拒绝/失败都能看到为什么）
        let table = &card["body"][0];
        let columns = table["props"]["columns"].as_array().unwrap();
        let result = columns
            .iter()
            .find(|c| c["key"] == "result")
            .expect("结果列存在");
        let stack = result["body"]["body"].as_array().unwrap();
        assert!(stack.len() >= 2, "结果列要有原因副行");
    }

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
        // 「复制地址」是单步 copy 动作（旧版公网地址旁的复制按钮）
        let copy = chain(&manage_button(&schema, "复制地址"));
        assert_eq!(copy[0]["type"], "copy");
        assert_eq!(copy[0]["props"]["text"], "${record.public_addr}");
        // 「定时规则」打开规则抽屉
        assert_eq!(
            chain(&manage_button(&schema, "定时规则"))[0]["type"],
            "drawer"
        );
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
}
