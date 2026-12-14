//! 安全策略页：预设切换、全局覆盖（继承基线或写死）、国家名单。
//!
//! 与经典页的草稿模型（每字段「继承 / 覆盖」徽标 + 单字段恢复按钮）不同，这里回归
//! 「一张表单一张卡」：初值是生效值，提交全量字段，**继承语义由服务端归一化承担**
//! （`security::normalize_ui_patch`：等于基线的值自动并入 `reset` 回到继承）。
//! 这样经典界面与 SDUI 共用同一个 `PATCH /api/security`，两边语义不会漂移。
//!
//! 严格收紧的前端预检不做：`rules.validator` 够不着三档基线数据（作用域只有本表单），
//! 服务端的 `check_strict_tightening` 是唯一裁决者，422 的静态错误文案负责把原因说清。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::Node;
use super::super::parts::{confirm, half};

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
                "三层合并：预设基线 → 本页全局覆盖 → 单客户端策略。输入框显示的是生效值；\
                 把字段改回预设基线值即回到「继承」，不会留下覆盖。\
                 每次保存会清空 fail2ban 封禁状态，新策略立即生效；\
                 allow_insecure 与 allow_plaintext_token 只能在 TOML 修改，管理面不允许放宽。",
            )
            .test_id("security-note"),
        preset_card(ctx),
        access_card(ctx),
        capacity_card(ctx),
        limit_card(ctx),
        cred_card(ctx),
        geo_card(ctx),
    ];

    Node::new("page")
        .source_with(json!({
            "url": ctx.url("/api/security"),
            "autoRefresh": REFRESH_MS,
        }))
        .body(body)
        .build()
}

/// 预设卡：radio 三档 + 「同时清除覆盖」勾选 + 「清除全部覆盖」。
///
/// radio 不设 defaultValue——字段值回退链的第一级是数据域同名标识符，页面 source
/// 里正好有 `preset`，选中态天然跟随当前预设。
fn preset_card(ctx: &UiCtx) -> Node {
    Node::new("card")
        .prop("title", "安全预设")
        .prop("subtitle", "预设决定所有「继承」项的基线；显式覆盖不受切换影响")
        .body([Node::new("form")
            .prop(
                "api",
                json!({ "method": "PATCH", "url": ctx.url("/api/security") }),
            )
            .prop("submitMode", "api")
            // 提交体是内核的 dirty values：radio 勾了新档、checkbox 勾了清除，就发什么。
            // 「同时清除覆盖」用字段 `clear_overrides` 携带（服务端展开成完整 reset 清单）——
            // api.data 的表达式作用域里没有 values（实测只发 `{preset}` 之外的死数据），
            // 表单值只有随默认提交体这一条路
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
                // 有显式覆盖才出现。strict 的收紧校验针对「合并后的生效值」：
                // 覆盖里若已有放宽项，不勾这个直接切 strict 会 422——提示写明因果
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
                    // 独立的「清除全部覆盖」按钮：动作链里发 request，作用域是页面数据域
                    // （override_keys 可达），不依赖表单 values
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
                                        // 请求体必须是 `api.data` 的**单个模板**（对象字面量）：
                                        // request 动作 props 下的 data 不求值，实测发出 `{}`（§16.2-6）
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
                        ),
                    Node::new("button")
                        .prop("text", "切换预设")
                        .prop("color", "primary")
                        .action(json!({ "type": "submit" })),
                ],
            )
            .prop("onSuccess", json!([{ "type": "refreshPage" }]))])
        .test_id("security-preset")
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

/// 国家名单：一对字符串键，「清空」必须显式发空串（null = 不修改），所以服务端
/// 归一化跳过这两项；GeoIP 库不可用时保存会被 422 挡住
fn geo_card(ctx: &UiCtx) -> Node {
    policy_card(
        ctx,
        "security-geo",
        "来源与国家",
        "全局是下限，隧道只能更严",
        vec![
            Node::new("textarea")
                .prop("name", "allow_countries")
                .prop("label", "仅允许来源国家/地区")
                .prop("placeholder", "CN, JP（留空 = 不按国家限制）")
                .prop("rows", 2)
                .prop(
                    "hint",
                    "ISO 3166-1 两位码，逗号分隔；与隧道同时配置时取交集——隧道不能放宽全局",
                ),
            Node::new("textarea")
                .prop("name", "deny_countries")
                .prop("label", "拒绝来源国家/地区")
                .prop("placeholder", "RU（留空 = 不拒绝）")
                .prop("rows", 2)
                .prop("hint", "拒绝名单优先，且与隧道的拒绝名单取并集"),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    fn form_of<'a>(schema: &'a Value, key: &str) -> &'a Value {
        let card = schema["body"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["testId"] == key)
            .unwrap_or_else(|| panic!("找不到卡片 {key}"));
        &card["body"][0]
    }

    #[test]
    fn every_policy_card_patches_the_shared_endpoint_with_effective_initials() {
        let schema = schema();
        for key in [
            "security-access",
            "security-capacity",
            "security-limit",
            "security-cred",
            "security-geo",
        ] {
            let form = form_of(&schema, key);
            assert_eq!(form["type"], "form", "{key}");
            assert_eq!(form["props"]["api"]["method"], "PATCH", "{key}");
            assert_eq!(form["props"]["api"]["url"], "/api/security", "{key}");
            // 初值就是生效值；提交全量字段，「改回基线值 = 继承」由服务端归一化承担
            assert_eq!(form["dataExp"], "${effective}", "{key}");
            // 数据到达前不渲染表单，否则字段会把「空」写进表单值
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
        assert_eq!(
            names("security-geo"),
            vec!["allow_countries", "deny_countries"]
        );
    }

    #[test]
    fn preset_card_submits_dirty_values_and_offers_bulk_reset() {
        let schema = schema();
        let form = form_of(&schema, "security-preset");
        // 提交体走内核默认（dirty values）：radio 与「同时清除覆盖」勾选都靠它上送；
        // api.data 的表达式作用域里没有 values（实测），所以请求体不能在这里拼
        assert_eq!(form["props"]["data"], Value::Null);
        assert_eq!(form["props"]["api"]["data"], Value::Null);
        let radio = &form["body"][0];
        assert_eq!(radio["type"], "radio");
        assert_eq!(radio["props"]["items"].as_array().unwrap().len(), 3);
        // 「同时清除覆盖」勾选只在有覆盖时出现；服务端把 clear_overrides 展开成 reset
        let clear_on_switch = &form["body"][1];
        assert_eq!(clear_on_switch["type"], "checkbox");
        assert_eq!(clear_on_switch["props"]["name"], "clear_overrides");
        assert_eq!(clear_on_switch["visibleOn"], "${override_keys.length > 0}");
        // 清除覆盖按钮：只在有覆盖时可见，动作链是确认框 → PATCH(reset) → 刷新
        let clear = form["content"]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["testId"] == "security-clear-overrides")
            .expect("清除覆盖按钮存在");
        assert_eq!(clear["visibleOn"], "${override_keys.length > 0}");
        let chain = clear["onEvent"]["click"]
            .as_array()
            .expect("清除覆盖是动作链");
        assert_eq!(chain[0]["type"], "confirm");
        assert_eq!(chain[1]["type"], "request");
        // 请求体在 api.data（单个模板对象字面量）里，不在 props.data
        assert_eq!(
            chain[1]["props"]["api"]["data"],
            "${ {preset: preset, reset: override_keys} }"
        );
        assert_eq!(chain[2]["type"], "refreshPage");
        // 提交按钮没有条件禁用：恒等提交交给服务端幂等（disabledOn 求值够不着 values）
        let submit = form["content"]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["action"]["type"] == "submit")
            .expect("提交按钮存在");
        assert_eq!(submit["props"].get("disabledOn"), None);
    }

    #[test]
    fn card_order_follows_the_classic_page_sections() {
        let schema = schema();
        let ids: Vec<&str> = schema["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["testId"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "security-note",
                "security-preset",
                "security-access",
                "security-capacity",
                "security-limit",
                "security-cred",
                "security-geo",
            ]
        );
    }
}
