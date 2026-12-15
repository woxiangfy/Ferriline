//! 安全策略页：预设切换、全局覆盖（继承基线或写死）、国家名单。
//!
//! 交互按用户要求改写（2026-12-15）：
//!
//! - **预设切换走弹窗**：右上角「切换预设」→ 弹窗里选三档 + 勾「同时清除覆盖」→
//!   提交成功后关弹窗并刷新页面；
//! - **控制段用竖向标签页**：访问控制 / 容量上限 / 限流与封禁 / 凭据与接入 / 来源与国家，
//!   每段一张卡，竖向标签比五张长卡片顺序堆叠更好找；
//! - **国家限制是三态**（不启用 / 白名单 / 黑名单）+ 一个自动补全多选输入框
//!   （对齐经典页 `ruleEditor`；初值走 `dataExp` + 提交回退，见 `geo_card`）。
//!
//! 与经典页的草稿模型（每字段「继承 / 覆盖」徽标 + 单字段恢复按钮）不同，这里回归
//! 「一张表单一张卡」：初值是生效值，提交全量字段，**继承语义由服务端归一化承担**
//! （`security::normalize_ui_patch`：等于基线的值自动并入 `reset` 回到继承）。
//! 这样经典界面与 SDUI 共用同一个 `PATCH /api/security`，两边语义不会漂移。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::Node;
use super::super::parts::{close, confirm, country_options, dialog_w, dismiss, half};

/// 策略改动由管理面写接口触发；30s 只用来兜住 CLI / 经典界面的改动
const REFRESH_MS: u64 = 30_000;

/// 保存失败的统一文案：内核读不到 4xx 响应体，原因只能静态写全
const SAVE_ERROR: &str = "保存失败：取值越界，或 strict 预设下只能收紧（不能放宽或关闭限制）；国家名单还需要 GeoIP 库可用";

pub fn schema(ctx: &UiCtx) -> Value {
    let body = vec![
        Node::new("alert")
            .prop("type", "info")
            .prop("variant", "tonal")
            .prop(
                "text",
                "三层合并：预设基线 → 本页全局覆盖 → 单客户端策略。当前预设 ${preset}，\
                 ${override_keys.length} 项显式覆盖。输入框显示的是生效值；\
                 把字段改回预设基线值即回到「继承」，不会留下覆盖。\
                 每次保存会清空 fail2ban 封禁状态，新策略立即生效；\
                 allow_insecure 与 allow_plaintext_token 只能在 TOML 修改，管理面不允许放宽。",
            )
            .test_id("security-note"),
        tabs(ctx),
    ];

    Node::new("page")
        .source_with(json!({
            "url": ctx.url("/api/security"),
            "autoRefresh": REFRESH_MS,
        }))
        .body(body)
        .content(
            "actions",
            [clear_overrides_button(ctx), switch_preset_button(ctx)],
        )
        .build()
}

/// 五个控制段做成竖向标签页
fn tabs(ctx: &UiCtx) -> Node {
    Node::new("tabs")
        .prop("direction", "vertical")
        .items(json!([
            {
                "key": "access",
                "label": "访问控制",
                "body": [access_card(ctx).build()],
            },
            {
                "key": "capacity",
                "label": "容量上限",
                "body": [capacity_card(ctx).build()],
            },
            {
                "key": "limit",
                "label": "限流与封禁",
                "body": [limit_card(ctx).build()],
            },
            {
                "key": "cred",
                "label": "凭据与接入",
                "body": [cred_card(ctx).build()],
            },
            {
                "key": "geo",
                "label": "来源与国家",
                "body": [geo_card(ctx).build()],
            },
        ]))
        .test_id("security-tabs")
}

/// 页头「切换预设」：弹窗里选档 + 可选清除覆盖，成功后关弹窗并刷新页面
fn switch_preset_button(ctx: &UiCtx) -> Node {
    Node::new("button")
        .prop("text", "切换预设")
        .prop("color", "primary")
        .on("click", json!([preset_dialog(ctx)]))
        .test_id("security-switch-preset")
}

fn preset_dialog(ctx: &UiCtx) -> Value {
    dialog_w(
        "切换安全预设",
        560,
        // 弹窗作用域带上当前预设与覆盖清单，radio 初值与「清除覆盖」可见性都要用
        json!({ "preset": "${preset}", "override_keys": "${override_keys}" }),
        vec![
            Node::new("alert")
                .prop("type", "info")
                .prop("variant", "tonal")
                .prop("density", "compact")
                .prop(
                    "text",
                    "预设决定所有「继承」项的基线；显式覆盖不受切换影响。\
                     若覆盖与 strict 冲突，切换会被拒绝——可以勾选「同时清除全部覆盖」。",
                ),
            Node::new("form")
                .prop(
                    "api",
                    json!({ "method": "PATCH", "url": ctx.url("/api/security") }),
                )
                // 提交体是内核的 dirty values：radio 勾了新档、checkbox 勾了清除，就发什么
                .prop("successMessage", "预设已切换，继承项已跟随新基线")
                .prop("errorMessage", SAVE_ERROR)
                .prop("actionsAlign", "end")
                .body([
                    Node::new("radio")
                        .prop("name", "preset")
                        .prop("label", "预设")
                        .prop("inline", true)
                        .prop(
                            "items",
                            json!([
                                { "label": "strict — 只放行加密接入，白名单强制", "value": "strict" },
                                { "label": "balanced — 加密与明文都可用（推荐）", "value": "balanced" },
                                { "label": "compat — 放宽限流，迁移期临时用", "value": "compat" },
                            ]),
                        ),
                    // 有显式覆盖才出现；strict 的收紧校验针对「合并后的生效值」
                    Node::new("checkbox")
                        .prop("name", "clear_overrides")
                        .prop("label", "同时清除全部覆盖")
                        .prop(
                            "hint",
                            "不清除时这些项会保留当前值；若覆盖与 strict 冲突，切换会被拒绝",
                        )
                        .visible_on("${override_keys.length > 0}")
                        .test_id("security-clear-on-switch"),
                ])
                .content(
                    "actions",
                    [
                        Node::new("button")
                            .prop("text", "取消")
                            .prop("variant", "outlined")
                            .action(close()),
                        Node::new("button")
                            .prop("text", "切换预设")
                            .prop("color", "primary")
                            .action(json!({ "type": "submit" })),
                    ],
                )
                // 成功后关弹窗 + 刷新页面（串行会被 close 截断）
                .prop("onSuccess", json!([dismiss()])),
        ],
        vec![],
    )
}

/// 页头「清除全部覆盖」：有覆盖才出现；动作链 = 确认 → PATCH(reset) → 刷新
fn clear_overrides_button(ctx: &UiCtx) -> Node {
    Node::new("button")
        .prop("text", "清除全部覆盖")
        .prop("variant", "outlined")
        .prop("color", "error")
        .visible_on("${override_keys.length > 0}")
        .test_id("security-clear-overrides")
        .on(
            "click",
            json!([
                confirm(
                    "清除全部覆盖？",
                    "所有显式覆盖会回到当前预设的基线值，本页参数随后完全由预设决定。",
                    "清除覆盖",
                    "error",
                ),
                json!({
                    "type": "request",
                    "props": {
                        // 请求体必须是 `api.data` 的单个模板（对象字面量）
                        "api": {
                            "method": "PATCH",
                            "url": ctx.url("/api/security"),
                            "data": "${ {preset: preset, reset: override_keys} }",
                        },
                        "successMessage": "已回到预设基线",
                        "errorMessage": SAVE_ERROR,
                    },
                }),
                { "type": "refreshPage" },
            ]),
        )
}

/// 数值字段：字符串进出，服务端归一化负责转回数字（见文件头注释）
fn number_field(name: &str, label: &str, hint: &str) -> Node {
    half(
        Node::new("input-text")
            .prop("name", name)
            .prop("label", label)
            .prop("type", "number")
            .prop("hint", hint)
            .prop(
                "rules",
                json!({
                    "pattern": { "pattern": "^[0-9]*$", "full": true, "message": "只能填非负整数" },
                }),
            ),
    )
}

/// 一张策略卡：初值是生效值，提交全量字段；「改回基线值 = 回到继承」由服务端归一化
fn policy_card(ctx: &UiCtx, key: &str, title: &str, subtitle: &str, fields: Vec<Node>) -> Node {
    Node::new("card")
        .prop("title", title)
        .prop("subtitle", subtitle)
        .body([Node::new("form")
            .prop("layout", "grid")
            .prop("columns", 2)
            // 初值 = 生效值，两步缺一不可（16 册 §19.2）：
            // 1. `visibleOn`：页面 source 是异步的，表单在数据到达前就 setup 的话，字段会把
            //    「空」写进表单值，之后作用域里再有同名键也读不回来了——门控到数据到达才渲染；
            // 2. `dataExp`：内核 Form 的 `data` / `initialValues` 只在 setup 取一次快照且
            //    `initialValues` 不接受字符串表达式，所以让作用域层按值求值并入节点作用域，
            //    字段再按「数据域同名标识符」回退拿到初值。
            .visible_on("${effective !== undefined}")
            .data_exp(json!("${effective}"))
            .prop(
                "api",
                json!({ "method": "PATCH", "url": ctx.url("/api/security") }),
            )
            .prop("successMessage", "策略已保存（已清空 fail2ban 状态）")
            .prop("errorMessage", SAVE_ERROR)
            .prop("actionsAlign", "end")
            .body(fields)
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
        .test_id(key)
}

fn access_card(ctx: &UiCtx) -> Node {
    policy_card(
        ctx,
        "security-access",
        "访问控制",
        "谁能接进来、被拒绝时看到什么",
        vec![
            half(
                Node::new("switch")
                    .prop("name", "ip_allowlist_enabled")
                    .prop("label", "强制 IP 白名单")
                    .prop(
                        "hint",
                        "开启后，未配置白名单的客户端直接拒绝接入；strict 下不能关闭",
                    ),
            ),
            half(
                Node::new("select")
                    .prop("name", "decoy_response")
                    .prop("label", "探测伪装")
                    .prop(
                        "items",
                        json!([
                            { "label": "nginx 404（像普通站点）", "value": "nginx404" },
                            { "label": "401 未授权", "value": "unauthorized" },
                            { "label": "直接断开连接", "value": "close" },
                        ]),
                    )
                    .prop(
                        "hint",
                        "未通过鉴权的探测得到什么响应；看起来像普通站点最难被扫出来",
                    ),
            ),
        ],
    )
}

fn capacity_card(ctx: &UiCtx) -> Node {
    policy_card(
        ctx,
        "security-capacity",
        "容量上限",
        "防止单点占满服务端资源",
        vec![
            number_field("max_clients", "客户端总数", "1–100000"),
            number_field("max_tunnels_per_client", "单客户端隧道数", "1–65535"),
            number_field(
                "max_streams_per_client",
                "单客户端并发流",
                "strict 下不能超过基线",
            ),
            number_field(
                "max_conns_global",
                "接入连接总数",
                "所有客户端加起来的握手连接上限",
            ),
            number_field("max_conns_per_ip", "单 IP 接入连接", "1–65535"),
        ],
    )
}

fn limit_card(ctx: &UiCtx) -> Node {
    policy_card(
        ctx,
        "security-limit",
        "限流与封禁",
        "失败尝试与探测的处置",
        vec![
            number_field(
                "accept_rate_per_tunnel",
                "每隧道 accept 速率（次/秒）",
                "0 = 不限；strict 下不能关闭",
            ),
            number_field(
                "probe_rate_per_min",
                "单 IP 探测限流（次/分）",
                "0 = 关闭；strict 下不能关闭",
            ),
            number_field("fail_window_secs", "失败统计窗口（秒）", "1–3600"),
            number_field(
                "fail_threshold",
                "失败阈值（次）",
                "0 = 关闭 fail2ban；strict 下不能关闭",
            ),
            number_field("block_secs", "封禁时长（秒）", "1–86400"),
        ],
    )
}

fn cred_card(ctx: &UiCtx) -> Node {
    policy_card(
        ctx,
        "security-cred",
        "凭据与接入",
        "新建客户端的默认时效",
        vec![
            number_field(
                "token_ttl_days",
                "凭据有效期（天）",
                "0 = 不限；strict 下不能不限",
            ),
            number_field(
                "token_grace_hours",
                "轮换宽限期（小时）",
                "重置接入码后旧凭据还能用多久",
            ),
            number_field(
                "enroll_ttl_hours",
                "首次接入时限（小时）",
                "0 = 不限；strict 下不能不限",
            ),
        ],
    )
}

/// 国家名单：三态（不启用 / 白名单 / 黑名单）+ 单个自动补全多选
///
/// 全局只存 allow / deny 两列；三态是互斥表达——提交时把选中的那一列写成名单，
/// 另一列显式发空串（`null` 在服务端是「不修改」，清不掉旧名单）。
/// 名单只有**一个**输入框（候选是全部 ISO 码），上一版「常用国家多选 + 文本补充」
/// 是两个入口表达同一个值，用户明确要求合并。
fn geo_card(ctx: &UiCtx) -> Node {
    Node::new("card")
        .prop("title", "来源与国家")
        .prop("subtitle", "全局是下限，隧道只能更严")
        .body([Node::new("form")
            .prop("layout", "grid")
            .prop("columns", 2)
            // 数据到达前不渲染（纯展示层门控；初值可靠性靠下面的 dataExp 回退）
            .visible_on("${effective !== undefined}")
            // 初值走节点级 `dataExp`（按值求值、随 source 到达响应式更新）：表单在
            // source 到达前就会 setup，`data` 那份快照会在此时抛错并把「空」写死，
            // 之后 radio 全不选中、多选框只剩表达式原文。表达式里 `effective` 未到时
            // 走默认分支，字段按「数据域同名标识符」实时回退。
            .data_exp(json!({
                "country_mode": "${effective ? (effective.allow_countries ? 'allow' : (effective.deny_countries ? 'deny' : 'none')) : 'none'}",
                "country_list": "${splitCodes(effective ? (effective.allow_countries || effective.deny_countries || '') : '')}",
            }))
            .prop("submitMode", "event")
            .prop("actionsAlign", "end")
            .body([
                half(
                    Node::new("radio")
                        .prop("name", "country_mode")
                        .prop("label", "国家 / 地区限制")
                        .prop("inline", true)
                        .prop(
                            "items",
                            json!([
                                { "label": "不启用", "value": "none" },
                                { "label": "黑名单", "value": "deny" },
                                { "label": "白名单", "value": "allow" },
                            ]),
                        )
                        .prop(
                            "hint",
                            "白名单只放行名单内国家；黑名单拒绝名单内国家，其余放行",
                        ),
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
                    .prop("items", country_options())
                    .prop(
                        "hint",
                        "ISO 3166-1 两位码，输入即筛；点选或回车加入，可逐个移除",
                    )
                    .visible_on("${country_mode !== 'none'}"),
            ])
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
            .on(
                "submit",
                json!({
                    "actions": [
                        {
                            "type": "request",
                            "props": {
                                "api": {
                                    "method": "PATCH",
                                    "url": ctx.url("/api/security"),
                                    // 三态折算：只写选中的一列，另一列显式清空。
                                    // `values` 只有用户动过的字段，没动的回退到 dataExp
                                    // 的初值——否则「只点保存」会把两条名单一起清掉。
                                    "data": "${ {allow_countries: ((values.country_mode === undefined ? country_mode : values.country_mode) === 'allow') ? joinCountries(values.country_list === undefined ? country_list : values.country_list) : '', deny_countries: ((values.country_mode === undefined ? country_mode : values.country_mode) === 'deny') ? joinCountries(values.country_list === undefined ? country_list : values.country_list) : ''} }",
                                },
                                "messages": {
                                    "success": "策略已保存（已清空 fail2ban 状态）",
                                    "error": SAVE_ERROR,
                                },
                            },
                        },
                        { "type": "refreshPage" },
                    ],
                }),
            )])
        .test_id("security-geo")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 在整棵 Schema 里按 testId 找节点（控制段现在在 tabs.items[].body 里）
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

    fn card<'a>(schema: &'a Value, key: &str) -> &'a Value {
        find_by_id(schema, key).unwrap_or_else(|| panic!("找不到卡片 {key}"))
    }

    fn form_of<'a>(schema: &'a Value, key: &str) -> &'a Value {
        &card(schema, key)["body"][0]
    }

    #[test]
    fn every_policy_card_patches_the_shared_endpoint_with_effective_initials() {
        let schema = schema();
        for key in [
            "security-access",
            "security-capacity",
            "security-limit",
            "security-cred",
        ] {
            let form = form_of(&schema, key);
            assert_eq!(form["type"], "form", "{key}");
            assert_eq!(form["props"]["api"]["method"], "PATCH", "{key}");
            assert_eq!(form["props"]["api"]["url"], "/api/security", "{key}");
            assert_eq!(form["dataExp"], "${effective}", "{key}");
            assert_eq!(form["visibleOn"], "${effective !== undefined}", "{key}");
            assert!(
                form["props"].get("initialValues").is_none(),
                "initialValues 不接受字符串表达式：{key}"
            );
        }
    }

    #[test]
    fn field_names_match_the_backend_whitelist() {
        let schema = schema();
        let names = |key: &str| -> Vec<String> {
            form_of(&schema, key)["body"]
                .as_array()
                .unwrap()
                .iter()
                .map(|node| node["props"]["name"].as_str().unwrap_or("?").to_string())
                .collect()
        };
        assert_eq!(
            names("security-access"),
            vec!["ip_allowlist_enabled", "decoy_response"]
        );
        assert_eq!(
            names("security-capacity"),
            vec![
                "max_clients",
                "max_tunnels_per_client",
                "max_streams_per_client",
                "max_conns_global",
                "max_conns_per_ip",
            ]
        );
        assert_eq!(
            names("security-limit"),
            vec![
                "accept_rate_per_tunnel",
                "probe_rate_per_min",
                "fail_window_secs",
                "fail_threshold",
                "block_secs",
            ]
        );
        assert_eq!(
            names("security-cred"),
            vec!["token_ttl_days", "token_grace_hours", "enroll_ttl_hours"]
        );
        assert_eq!(names("security-geo"), vec!["country_mode", "country_list"]);
    }

    #[test]
    fn switch_preset_is_a_dialog_that_refreshes_after_success() {
        let schema = schema();
        let button = find_by_id(&schema, "security-switch-preset").expect("切换预设按钮");
        let dialog = &button["onEvent"]["click"][0];
        assert_eq!(dialog["type"], "dialog");
        assert_eq!(dialog["props"]["data"]["preset"], "${preset}");
        let form = &dialog["content"]["body"][1];
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["api"]["url"], "/api/security");
        let radio = &form["body"][0];
        assert_eq!(radio["type"], "radio");
        assert_eq!(radio["props"]["items"].as_array().unwrap().len(), 3);
        // 成功后关弹窗 + 刷新页面（parallel 避免 close 截断动作链）
        assert_eq!(form["props"]["onSuccess"][0]["type"], "parallel");
        let close = form["props"]["onSuccess"][0]["props"]["actions"]
            .as_array()
            .unwrap();
        assert_eq!(close[0]["type"], "close");
        assert_eq!(close[1]["type"], "refreshPage");
    }

    #[test]
    fn sections_are_vertical_tabs() {
        let schema = schema();
        let tabs = find_by_id(&schema, "security-tabs").expect("竖向标签页");
        assert_eq!(tabs["type"], "tabs");
        assert_eq!(tabs["props"]["direction"], "vertical");
        let labels: Vec<&str> = tabs["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            vec![
                "访问控制",
                "容量上限",
                "限流与封禁",
                "凭据与接入",
                "来源与国家"
            ]
        );
    }

    /// 国家限制：三态 radio + 单个自动补全多选（候选是全部 ISO 码）
    #[test]
    fn geo_is_three_state_with_one_country_input() {
        let schema = schema();
        let form = form_of(&schema, "security-geo");
        let radio = &form["body"][0];
        assert_eq!(radio["type"], "radio");
        assert_eq!(radio["props"]["name"], "country_mode");
        let values: Vec<&str> = radio["props"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["none", "deny", "allow"]);
        let countries = &form["body"][1];
        assert_eq!(countries["type"], "autocomplete");
        assert_eq!(countries["props"]["name"], "country_list");
        assert_eq!(countries["props"]["multiple"], true);
        let items = countries["props"]["items"].as_array().unwrap();
        assert!(items.len() > 200, "候选应是全部 ISO 码：{}", items.len());
        // 初值必须走节点级 `dataExp`（逐键求值、随 source 响应式更新）：`data` 是原样
        // 键值对，对象里的 `${}` 不会被求值，页面表单 setup 又早于 source 到达
        assert!(
            form["data"].is_null(),
            "不要用 data 种子化页面表单：{}",
            form["data"]
        );
        let exp = form["dataExp"].as_object().expect("初值必须在 dataExp 里");
        assert_eq!(exp.len(), 2, "{exp:?}");
        for key in ["country_mode", "country_list"] {
            let value = exp[key].as_str().unwrap_or_else(|| panic!("{key} 缺失"));
            assert!(value.contains("effective"), "{key}: {value}");
        }
        assert!(exp["country_list"].as_str().unwrap().contains("splitCodes"));
        // 上一版的两个输入必须彻底消失
        let text = serde_json::to_string(&form).unwrap();
        assert!(!text.contains("country_picks"), "{text}");
        assert!(!text.contains("country_text"), "{text}");
        // 提交时把三态折算成两列，另一列显式清空
        let data = form["onEvent"]["submit"]["actions"][0]["props"]["api"]["data"]
            .as_str()
            .unwrap();
        assert!(data.contains("allow_countries"), "{data}");
        assert!(data.contains("deny_countries"), "{data}");
    }

    #[test]
    fn clear_overrides_only_shows_with_overrides() {
        let schema = schema();
        let clear = find_by_id(&schema, "security-clear-overrides").expect("清除覆盖按钮");
        assert_eq!(clear["visibleOn"], "${override_keys.length > 0}");
        let chain = clear["onEvent"]["click"].as_array().unwrap();
        assert_eq!(chain[0]["type"], "confirm");
        assert_eq!(
            chain[1]["props"]["api"]["data"],
            "${ {preset: preset, reset: override_keys} }"
        );
        assert_eq!(chain[2]["type"], "refreshPage");
    }
}
