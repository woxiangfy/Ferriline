//! 设置页：公网主机、端口区间、日志保留、数据面选路、管理员用户名与口令。
//!
//! 分组：公网与端口 / 日志与 UDP / 数据面 / 定时任务 / 管理面 / 修改口令，收进**竖向标签页**
//! （与安全策略页同款，内核 `tabs` 的 `direction: vertical`，条目是节点级 `items`：
//! `{ key, label, body }`）。每张卡片仍是一张独立表单：一张卡一个
//! 保存按钮，`PATCH /api/settings` 只带上这张卡里改动过的键（实测内核 Form 的 api 模式只发
//! dirty 值，空表单提交体是 `{}`），就不会出现「改了口令却把端口区间一起提交」这种事。
//!
//! 数值项用 `input-text type=number` 而不是 `number` 组件：`/api/settings` 返回的值本来就是
//! 字符串（库里存的就是文本），`number` 组件会把初值按数字解析，遇到未设置的项会先变成 `0`
//! 再被当成「改过」提交。字符串进字符串出，服务端的 `validate_setting_value` 是唯一裁决者。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::Node;
use super::super::parts::{half, number_field, refresh_button};

pub fn schema(ctx: &UiCtx) -> Value {
    Node::new("page")
        // 全站不自刷新：页头提供手动刷新
        .source(ctx.url("/api/settings"))
        .content("actions", [refresh_button()])
        .body([
            // 页面标题由顶栏路由 meta 承担；输入框总说明不再作为页头提示占用空间
            // （各字段 hint 常显，保存口径见设置页各卡片与文档）
            Node::new("tabs")
                .prop("direction", "vertical")
                .items(json!([
                    {
                        "key": "net",
                        "label": "公网与端口",
                        "body": [net_card(ctx).build()],
                    },
                    {
                        "key": "logs",
                        "label": "日志与 UDP",
                        "body": [logs_card(ctx).build()],
                    },
                    {
                        "key": "plane",
                        "label": "数据面",
                        "body": [plane_card(ctx).build()],
                    },
                    {
                        "key": "commands",
                        "label": "命令通道",
                        "body": [commands_card(ctx).build()],
                    },
                    {
                        "key": "schedule",
                        "label": "定时任务",
                        "body": [schedule_card(ctx).build()],
                    },
                    {
                        "key": "admin",
                        "label": "管理面",
                        "body": [admin_card(ctx).build()],
                    },
                    {
                        "key": "password",
                        "label": "修改口令",
                        "body": [password_card(ctx).build()],
                    },
                ]))
                .test_id("settings-tabs"),
        ])
        .build()
}

/// 公网与端口：接入码里的地址提示与自动分配的端口区间
fn net_card(ctx: &UiCtx) -> Node {
    card_with(
        ctx,
        "公网与端口",
        "接入码里的地址提示与自动分配的端口区间",
        vec![
            Node::new("input-text")
                .prop("name", "public_host")
                .prop("label", "公网主机名")
                .prop("placeholder", "tunnel.example.com")
                .prop("hint", "生成客户端启动命令时的地址提示；接入码本身不含地址"),
            Node::new("input-text")
                .prop("name", "port_range_reserved")
                .prop("label", "保留端口")
                .prop("placeholder", "10022, 10443")
                .prop("hint", "逗号分隔，自动分配时会跳过这些端口"),
            number_field(
                "port_range_start",
                "端口区间起点",
                "当前生效值，默认 10000；不能留空，改动只影响之后自动分配的隧道",
            )
            .prop("placeholder", "默认 10000"),
            number_field(
                "port_range_end",
                "端口区间终点",
                "当前生效值，默认 20000；不能留空",
            )
            .prop("placeholder", "默认 20000"),
        ],
        // 端口区间两栏显示**当前生效值**：`items` 里只有显式设过的项，
        // 没设过就为空，看不出区间实际是多少。`&` 是内核的展开键：把 items 整块并进
        // 节点作用域后，再用两行把生效值覆盖上去。
        json!({
            "&": "${items}",
            "port_range_start": "${items.port_range_start || (port_range ? port_range.start : '')}",
            "port_range_end": "${items.port_range_end || (port_range ? port_range.end : '')}",
        }),
    )
    .test_id("settings-net")
}

/// 日志与 UDP：连接记录的存储边界与 UDP 会话回收
fn logs_card(ctx: &UiCtx) -> Node {
    card(
        ctx,
        "日志与 UDP",
        "连接记录的存储边界与 UDP 会话回收",
        vec![
            number_field(
                "log_retention_days",
                "连接日志保留（天）",
                "默认 3；体积由连接速率决定，高频部署建议 1–3 天",
            )
            .prop("placeholder", "默认 3"),
            number_field(
                "log_max_rows",
                "连接日志行数上限",
                "默认 2000000；0 = 不限制；超出后按最旧优先删除，用来兜住磁盘与备份体积",
            )
            .prop("placeholder", "默认 2000000"),
            number_field(
                "traffic_minute_days",
                "分钟级流量保留（天）",
                "默认 3；每分钟采样的聚合桶；只影响曲线细节与磁盘，不影响总量",
            )
            .prop("placeholder", "默认 3"),
            number_field(
                "traffic_hour_days",
                "小时级流量保留（天）",
                "默认 60",
            )
            .prop("placeholder", "默认 60"),
            number_field(
                "traffic_day_days",
                "天级流量保留（天）",
                "默认 400；天级是跨月/同比口径的唯一来源；调小会让历史趋势立即被清掉",
            )
            .prop("placeholder", "默认 400"),
            number_field(
                "udp_session_idle_secs",
                "UDP 会话空闲回收（秒）",
                "默认 60",
            )
            .prop("placeholder", "默认 60"),
            number_field(
                "max_udp_sessions_per_tunnel",
                "每隧道 UDP 会话上限",
                "默认 8192",
            )
            .prop("placeholder", "默认 8192"),
            // 15 册 §5.3：全局开关，值是字符串（库里存文本，validate 只认 0/1）
            Node::new("select")
                .prop("name", "log_denied_connections")
                .prop("label", "拒绝连接入表")
                .prop("defaultValue", "0")
                .data_items(json!([
                        { "label": "关闭（默认）", "value": "0" },
                        { "label": "开启", "value": "1" },
                    ]))
                .prop(
                    "hint",
                    "开启后把被规则拒绝的连接写入连接日志：首条立即记录，其后同一条规则每分钟最多一行，行内次数为上一窗口合并数",
                ),
        ],
    )
    .test_id("settings-logs")
}

/// 命令通道：管理面下发命令的总开关（热生效；默认关闭）
fn commands_card(ctx: &UiCtx) -> Node {
    card(
        ctx,
        "命令通道",
        "管理面下发命令到客户端的全局开关（热生效）",
        vec![
            Node::new("select")
                .prop("name", "commands_enabled")
                .prop("label", "允许下发命令")
                .prop("defaultValue", "0")
                .data_items(json!([
                    { "label": "关闭（默认）", "value": "0" },
                    { "label": "开启", "value": "1" },
                ]))
                .prop(
                    "hint",
                    "默认关闭；开启后还需客户端 frlc.toml 的 [commands] enabled = true，且仅经加密承载并协商 command.v1 后可用",
                ),
        ],
    )
    .test_id("settings-commands")
}

/// 数据面：同一客户端有多个接入点时，数据流走哪一条会话
fn plane_card(ctx: &UiCtx) -> Node {
    card_with(
        ctx,
        "数据面",
        "同一客户端有多个接入点时，数据流走哪一条会话",
        vec![
            Node::new("select")
                .prop("name", "data_plane")
                .prop("label", "选路策略")
                .prop("defaultValue", "primary_backup")
                .data_items(json!([
                    { "label": "主备（默认）", "value": "primary_backup" },
                    { "label": "轮转", "value": "round_robin" },
                ]))
                .prop(
                    "hint",
                    "主备：固定走最早建立的会话，断了新连接自动落到另一条；轮转：每条新连接换一条",
                ),
            number_field(
                "max_sessions_per_client",
                "每客户端每传输族会话上限",
                "1–16 的整数；未设置取 CPU 核数且最多 8；改完下一次握手生效，只拒新槽位不踢在线会话；吞吐叠加需选「轮转」且客户端 sessions > 1",
            )
            .prop("placeholder", "默认 CPU 核数（≤8）"),
        ],
        // `items` 里只有显式设过的项：未设置时显示生效值（默认随 CPU 核数，封顶 8）
        json!({
            "&": "${items}",
            "max_sessions_per_client": "${items.max_sessions_per_client || (max_sessions ? max_sessions.effective : '')}",
        }),
    )
    .test_id("settings-plane")
}

/// 定时任务：隧道定时开关的全局暂停（规则在各隧道的「定时」里配置）
fn schedule_card(ctx: &UiCtx) -> Node {
    card(
        ctx,
        "定时任务",
        "隧道定时开关的全局暂停（规则在各隧道的「定时」里配置）",
        vec![
            Node::new("select")
                .prop("name", "tunnel_schedule_enabled")
                .prop("label", "定时调度")
                .prop("defaultValue", "0")
                .data_items(json!([
                    { "label": "暂停（默认，不执行任何规则）", "value": "0" },
                    { "label": "运行（按规则自动开关隧道）", "value": "1" },
                ]))
                .prop(
                    "hint",
                    "暂停期间到点的规则不执行、恢复后也不补执行；规则不会改动隧道，只写启用状态",
                ),
        ],
    )
    .test_id("settings-schedule")
}

/// 管理面：登录名与口令
fn admin_card(ctx: &UiCtx) -> Node {
    card(
        ctx,
        "管理面",
        "登录名与口令",
        vec![
            Node::new("input-text")
                .prop("name", "admin_username")
                .prop("label", "管理员用户名")
                .prop("placeholder", "admin")
                .prop("hint", "改完请用新用户名重新登录；当前已登录的会话仍然有效"),
        ],
    )
    .test_id("settings-admin")
}

/// 一张设置卡片：表单的初值就是 `/api/settings` 的 `items`（库里显式设过的项）
fn card(ctx: &UiCtx, title: &str, subtitle: &str, fields: Vec<Node>) -> Node {
    card_with(ctx, title, subtitle, fields, json!("${items}"))
}

/// [`card`] 的自定义初值版（端口区间那张卡要把生效值一并并进来）
fn card_with(ctx: &UiCtx, title: &str, subtitle: &str, fields: Vec<Node>, data_exp: Value) -> Node {
    Node::new("card")
        .prop("title", title)
        .prop("subtitle", subtitle)
        .body([Node::new("form")
            .prop("layout", "grid")
            .prop("columns", 2)
            // 初值 = 列表接口给的 items（没显式设过的项留空、由服务端取默认），两步缺一不可
            // （16 册 §19.2）：`visibleOn` 门控到数据到达才渲染（表单在数据到达前 setup 的话，
            // 字段会把「空」写进表单值，之后作用域里再有同名键也读不回来）；`dataExp` 让作用域层
            // 按值求值并入节点作用域，字段按「数据域同名标识符」回退拿到初值
            .visible_on("${items !== undefined}")
            .data_exp(data_exp)
            .prop(
                "api",
                json!({ "method": "PATCH", "url": ctx.url("/api/settings") }),
            )
            .prop("successMessage", "设置已保存（只提交改动过的项）")
            .prop("actionsAlign", "end")
            .body(fields.into_iter().map(half).collect::<Vec<_>>())
            .content(
                "actions",
                [
                    Node::new("button")
                        .prop("text", "保存")
                        .prop("color", "primary")
                        .action(json!({ "type": "submit" })),
                    Node::new("button")
                        .prop("text", "重置")
                        .prop("variant", "outlined")
                        .action(json!({ "type": "reset" })),
                ],
            )
            .prop("onSuccess", json!([{ "type": "refreshPage" }]))])
}

/// 修改口令：与设置无关（写的是 `admin_password_hash`，不是 `SETTING_KEYS`），单独一张卡
///
/// 请求体只认 `current` / `new_password`，多带一个 `confirm` 会被服务端忽略——
/// 所以「两次输入一致」只能在这里用字段规则挡住。
fn password_card(ctx: &UiCtx) -> Node {
    Node::new("card")
        .prop("title", "修改口令")
        .prop(
            "subtitle",
            "修改成功后其他已登录的会话会立即失效（当前会话保留）",
        )
        .body([Node::new("form")
            .prop("layout", "grid")
            .prop("columns", 2)
            .prop(
                "api",
                json!({ "method": "POST", "url": ctx.url("/api/auth/password") }),
            )
            .prop("successMessage", "口令已修改，下次登录请用新口令")
            .prop("resetOnSuccess", true)
            .prop("actionsAlign", "end")
            .body([
                half(
                    Node::new("input-text")
                        .prop("name", "current")
                        .prop("label", "当前口令")
                        .prop("type", "password")
                        .prop("required", true)
                        .prop("autocomplete", "current-password"),
                ),
                half(
                    Node::new("input-text")
                        .prop("name", "new_password")
                        .prop("label", "新口令")
                        .prop("type", "password")
                        .prop("required", true)
                        .prop("autocomplete", "new-password")
                        .prop(
                            "rules",
                            json!({
                                "minLength": 8,
                                "messages": { "minLength": "新口令至少 8 位" },
                            }),
                        ),
                ),
                half(
                    Node::new("input-text")
                        .prop("name", "confirm")
                        .prop("label", "确认新口令")
                        .prop("type", "password")
                        .prop("required", true)
                        .prop("autocomplete", "new-password")
                        .prop(
                            "rules",
                            json!({
                                "validator": "${value === values.new_password}",
                                "messages": { "validator": "两次输入的新口令不一致" },
                            }),
                        ),
                ),
            ])
            .content(
                "actions",
                [Node::new("button")
                    .prop("text", "修改口令")
                    .prop("color", "primary")
                    .action(json!({ "type": "submit" }))],
            )])
        .test_id("settings-password")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 在整棵 Schema 里按 testId 找节点（卡片现在在 tabs.items[].body 里）
    fn find_by_id<'a>(node: &'a Value, id: &str) -> Option<&'a Value> {
        if node.get("testId").and_then(Value::as_str) == Some(id) {
            return Some(node);
        }
        match node {
            Value::Object(map) => map.values().find_map(|child| find_by_id(child, id)),
            Value::Array(items) => items.iter().find_map(|child| find_by_id(child, id)),
            _ => None,
        }
    }

    fn form_of<'a>(schema: &'a Value, key: &str) -> &'a Value {
        let card = find_by_id(schema, key).unwrap_or_else(|| panic!("找不到卡片 {key}"));
        &card["body"][0]
    }

    fn field_names(form: &Value) -> Vec<String> {
        form["body"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["props"]["name"].as_str().unwrap_or("?").to_string())
            .collect()
    }

    #[test]
    fn every_settings_card_patches_only_dirty_items() {
        let schema = schema();
        for key in [
            "settings-net",
            "settings-logs",
            "settings-plane",
            "settings-commands",
            "settings-schedule",
            "settings-admin",
        ] {
            let form = form_of(&schema, key);
            assert_eq!(form["type"], "form", "{key}");
            assert_eq!(form["props"]["api"]["method"], "PATCH", "{key}");
            assert_eq!(form["props"]["api"]["url"], "/api/settings", "{key}");
            // 初值就是列表接口给的 items：没显式设过的项留空，由服务端取默认
            match key {
                "settings-net" => {
                    // 端口区间那张卡多并两行生效值（`&` 展开 items 后覆盖）
                    assert_eq!(form["dataExp"]["&"], "${items}", "{key}");
                    assert!(
                        form["dataExp"]["port_range_start"]
                            .as_str()
                            .is_some_and(|exp| exp.contains("port_range.start")),
                        "端口区间起点要显示生效值：{key}"
                    );
                    assert!(
                        form["dataExp"]["port_range_end"]
                            .as_str()
                            .is_some_and(|exp| exp.contains("port_range.end")),
                        "端口区间终点要显示生效值：{key}"
                    );
                }
                "settings-plane" => {
                    // 数据面卡同样并入「会话上限生效值」
                    assert_eq!(form["dataExp"]["&"], "${items}", "{key}");
                    assert!(
                        form["dataExp"]["max_sessions_per_client"]
                            .as_str()
                            .is_some_and(|exp| exp.contains("max_sessions.effective")),
                        "会话上限要显示生效值：{key}"
                    );
                }
                _ => assert_eq!(form["dataExp"], "${items}", "{key}"),
            }
            // 数据到达前不渲染表单，否则字段会把「空」写进表单值
            assert_eq!(form["visibleOn"], "${items !== undefined}", "{key}");
            assert!(
                form["props"].get("initialValues").is_none(),
                "initialValues 不接受字符串表达式：{key}"
            );
        }
    }

    #[test]
    fn numeric_settings_stay_strings() {
        let schema = schema();
        let form = form_of(&schema, "settings-logs");
        let names = field_names(form);
        assert!(names.contains(&"log_retention_days".to_string()));
        assert!(names.contains(&"max_udp_sessions_per_tunnel".to_string()));
        // 数值项必须是 input-text（number 组件会把空初值当 0 提交）
        let field = &form["body"][0];
        assert_eq!(field["type"], "input-text");
        assert_eq!(field["props"]["type"], "number");
    }

    /// 数据面卡：会话上限数值项存在、字符串进出、带生效值并入（22 册 §3.2-4）
    #[test]
    fn plane_card_has_max_sessions_number_field() {
        let schema = schema();
        let form = form_of(&schema, "settings-plane");
        let names = field_names(form);
        assert_eq!(names, vec!["data_plane", "max_sessions_per_client"]);
        let field = &form["body"][1];
        assert_eq!(field["type"], "input-text");
        assert_eq!(field["props"]["type"], "number");
        assert!(
            field["props"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("1–16") && hint.contains("不踢")),
            "hint 应写明范围与只对新握手生效"
        );
        assert!(
            form["dataExp"]["max_sessions_per_client"]
                .as_str()
                .is_some_and(|exp| exp.contains("max_sessions ? max_sessions.effective : ''")),
            "未设置时应回落到顶层 max_sessions.effective"
        );
    }

    #[test]
    fn data_plane_select_defaults_to_primary_backup() {
        let schema = schema();
        let form = form_of(&schema, "settings-plane");
        let select = &form["body"][0];
        assert_eq!(select["type"], "select");
        assert_eq!(select["props"]["defaultValue"], "primary_backup");
        assert_eq!(select["data"]["items"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn password_form_checks_both_typed_values_locally() {
        let schema = schema();
        let form = form_of(&schema, "settings-password");
        assert_eq!(form["props"]["api"]["url"], "/api/auth/password");
        assert_eq!(
            field_names(form),
            vec!["current", "new_password", "confirm"]
        );
        // 两次输入一致只能在前端挡：服务端不认 confirm 字段
        let confirm = &form["body"][2];
        assert_eq!(
            confirm["props"]["rules"]["validator"],
            "${value === values.new_password}"
        );
        let new = &form["body"][1];
        assert_eq!(new["props"]["rules"]["minLength"], 8);
        // 成功后清空三个口令框
        assert_eq!(form["props"]["resetOnSuccess"], true);
    }

    /// 标签页为七段竖向标签页
    #[test]
    fn form_order_matches_the_settings_nav() {
        let schema = schema();
        let tabs = find_by_id(&schema, "settings-tabs").expect("设置页是竖向标签页");
        assert_eq!(tabs["type"], "tabs");
        assert_eq!(tabs["props"]["direction"], "vertical");
        let items = tabs["items"].as_array().unwrap();
        let keys: Vec<&str> = items.iter().filter_map(|t| t["key"].as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "net", "logs", "plane", "commands", "schedule", "admin", "password"
            ]
        );
        // 每个标签页的正文里都有那张卡（testId 保持不变，Playwright 按它定位）
        for (key, id) in items.iter().zip([
            "settings-net",
            "settings-logs",
            "settings-plane",
            "settings-commands",
            "settings-schedule",
            "settings-admin",
            "settings-password",
        ]) {
            assert!(
                serde_json::to_string(&key["body"]).unwrap().contains(id),
                "标签页 {} 缺卡片 {id}",
                key["key"]
            );
        }
    }

    /// 定时任务卡片：下拉只认 0/1，默认暂停（17 册拍板 D6）
    #[test]
    fn schedule_card_defaults_to_paused() {
        let schema = schema();
        let form = form_of(&schema, "settings-schedule");
        let select = &form["body"][0];
        assert_eq!(select["type"], "select");
        assert_eq!(select["props"]["name"], "tunnel_schedule_enabled");
        assert_eq!(select["props"]["defaultValue"], "0");
        assert_eq!(select["data"]["items"].as_array().unwrap().len(), 2);
    }

    /// 拒绝连接入表：全局开关下拉只认 0/1，默认关（15 册 §5.3）
    #[test]
    fn denied_connections_switch_defaults_to_off() {
        let schema = schema();
        let form = form_of(&schema, "settings-logs");
        let select = form["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["props"]["name"] == "log_denied_connections")
            .expect("日志与 UDP 卡有拒绝连接入表开关");
        assert_eq!(select["type"], "select");
        assert_eq!(select["props"]["defaultValue"], "0");
        let items = select["data"]["items"].as_array().unwrap();
        // 值必须是字符串：设置项库里存文本，数字会被当成另一档提交
        let values: Vec<&str> = items
            .iter()
            .map(|item| item["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["0", "1"]);
    }

    /// 命令通道开关：下拉只认 0/1，默认关（14 册 §2.6）
    #[test]
    fn commands_switch_defaults_to_off() {
        let schema = schema();
        let form = form_of(&schema, "settings-commands");
        let select = &form["body"][0];
        assert_eq!(select["type"], "select");
        assert_eq!(select["props"]["name"], "commands_enabled");
        assert_eq!(select["props"]["defaultValue"], "0");
        let values: Vec<&str> = select["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["0", "1"]);
    }

    /// 设置页字段名必须全在服务端可编辑白名单里（改键名或拼错会在这里被拦住）
    #[test]
    fn settings_fields_are_all_editable_keys() {
        let schema = schema();
        for card in [
            "settings-net",
            "settings-logs",
            "settings-plane",
            "settings-commands",
            "settings-schedule",
            "settings-admin",
        ] {
            let form = form_of(&schema, card);
            for name in field_names(form) {
                assert!(
                    crate::store::is_editable_setting(&name),
                    "{card} 的字段 {name} 不在 SETTING_KEYS 里"
                );
            }
        }
    }
}
