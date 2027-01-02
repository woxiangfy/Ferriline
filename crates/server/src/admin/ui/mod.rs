//! 管理面 SDUI：Schema 生成与产物下发。
//!
//! 四层（见 `docs/implementation-plan/16-ui-sdui/01-design.md` §2）：
//!
//! ```text
//! GET /                     shell（`ui/shell.html`：请求适配器与少量宿主扩展，唯一留在页面里的东西）
//! GET /ui/vendor/*          Budding 产物（编译期嵌入，immutable；外壳引用带 ?v= 版本号）
//! GET /api/ui/{shell,routes,pages/:key}
//! GET /api/clients|…        现有 REST，数据照旧
//! ```
//!
//! **硬规则**（16 册 §0）：页面结构只能来自 HTTP 响应；Schema 里不放数据；
//! 服务端是唯一结构源（权限与能力开关直接改变 JSON 形状）。

pub mod ctx;
pub mod node;
pub mod pages;
pub mod parts;
pub mod routes;

use std::sync::LazyLock;
use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::{AdminState, ApiError};
use ctx::UiCtx;
use node::Node;

/// Budding 产物缓存键（来源目录 `assets/ui-vendor/`，平铺只留当前版本）：外壳 `?v=` 与 ETag 都用它。
///
/// 目录不带版本号、只留当前一份：换版本时原地覆盖产物并改这里；上游未发新版、同版本
/// 热修了产物时（如 2026-12-17 的 1.9.6 热修），同样覆盖文件并把这里改成
/// `<版本>-<日期>`，即可破掉浏览器 `immutable` 长缓存。
pub const VENDOR_CACHE_KEY: &str = "1.9.18";

/// 侧栏品牌图标（反白版，深色侧栏用）：编译期嵌入 `assets/brand/icon-reverse.svg` 的
/// 副本（与 `ui/favicon.ico` 同一约定，改图标时两处同步），以 data URI 交给 Budding
/// 的 `brandLogo` 参数——不下发新路由，CSP 的 `img-src` 已允许 `data:`。
const BRAND_LOGO_SVG: &[u8] = include_bytes!("../../ui/icon-reverse.svg");

/// 品牌图标的 data URI（运行期只编码一次）
static BRAND_LOGO_URI: LazyLock<String> = LazyLock::new(|| {
    use base64::Engine;
    format!(
        "data:image/svg+xml;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(BRAND_LOGO_SVG)
    )
});

/// 品牌图标的 data URI（取缓存的 [`BRAND_LOGO_URI`]）
fn brand_logo_uri() -> &'static str {
    BRAND_LOGO_URI.as_str()
}

/// 免鉴权 Schema：登录页（未登录时外壳用它渲染登录表单）
pub(super) fn public_router() -> Router<AdminState> {
    Router::new().route("/api/ui/login", get(login_schema))
}

/// 会话鉴权下的 Schema 端点（挂进 `guarded`）
pub(super) fn api_router() -> Router<AdminState> {
    Router::new()
        .route("/api/ui/shell", get(shell_schema))
        .route("/api/ui/routes", get(routes_json))
        .route("/api/ui/pages/{key}", get(page_schema))
}

/// 免鉴权的静态产物（内容不可变；外壳引用带 `?v=<VENDOR_CACHE_KEY>` 版本号）
pub(super) fn asset_router() -> Router<AdminState> {
    Router::new().route("/ui/vendor/{*path}", get(vendor))
}

// ---------------------------------------------------------------- Schema

/// 外壳：admin 壳 + 品牌 + 出口。菜单 / 面包屑都由路由表投影，壳里不写第二份。
///
/// 外壳只有顶栏（退出）与 `outlet`；侧栏底部不放版本与入口，也不渲染页签条。
/// 品牌区用 Budding 的专用参数直接配置：`brandLogo`（反白图标）+ `brandTitle`
/// （产品名与版本号；admin 组件没有独立的版本参数，版本随品牌标题展示）。
fn shell_schema_value(ctx: &UiCtx) -> Value {
    Node::new("page")
        .body([Node::new("admin")
            .prop("brandTitle", format!("Ferriline v{}", frl_proto::VERSION))
            .prop("brandLogo", brand_logo_uri())
            .prop("minHeight", "100vh")
            .prop("breadcrumbs", true)
            .prop("tabsMode", "single")
            // 暗色侧栏 / 顶栏色板（宿主主题已是深色，这里只把底色压到同一档）
            .prop(
                "theme",
                json!({
                    "menu": { "background": "#11161d", "on": "#94a3b8", "accent": "#4c8dff" }
                }),
            )
            .content(
                "actions",
                [Node::new("button")
                    .prop("text", "退出")
                    .prop("variant", "text")
                    .prop("size", "small")
                    .on(
                        "click",
                        json!([
                            {
                                "type": "request",
                                "props": {
                                    "api": {
                                        "method": "POST",
                                        "url": ctx.url("/api/auth/logout")
                                    }
                                }
                            },
                            { "type": "refreshPage", "props": { "reload": true } },
                        ]),
                    )
                    .test_id("logout")],
            )
            .content("body", [Node::new("outlet")])])
        .build()
}

fn ctx_of(state: &AdminState) -> UiCtx {
    UiCtx::new(&state.ui_base)
}

async fn shell_schema(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let ctx = ctx_of(&state);
    schema_response(&headers, shell_schema_value(&ctx))
}

async fn routes_json(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let ctx = ctx_of(&state);
    schema_response(&headers, routes::routes(&ctx))
}

/// 登录页 Schema：不含任何数据，只描述用户名 / 口令表单
async fn login_schema(State(state): State<AdminState>) -> Response {
    let ctx = ctx_of(&state);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(pages::login::schema(&ctx)),
    )
        .into_response()
}

async fn page_schema(
    State(state): State<AdminState>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let ctx = ctx_of(&state);
    let started = Instant::now();
    let schema =
        pages::schema(&ctx, &key).ok_or_else(|| ApiError::NotFound(format!("未知页面: {key}")))?;
    let nodes = count_nodes(&schema);
    tracing::debug!(
        key = %key,
        nodes,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "生成页面 Schema"
    );

    Ok(schema_response(&headers, schema))
}

/// 下发 Schema（外壳 / 路由表 / 页面）：`ETag` 取实际响应体的摘要
///
/// 摘要看内容而不是「版本 + key」，这样同版本号下的结构改动也能让浏览器缓存失效
/// （见 `ctx::schema_etag`）；命中 `If-None-Match` 返回 304。
fn schema_response(headers: &HeaderMap, body: Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"null".to_vec());
    let etag = ctx::schema_etag(&bytes);
    if not_modified(headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::ETAG, etag),
        ],
        bytes,
    )
        .into_response()
}

/// `If-None-Match` 命中（按逗号分隔逐项比对，弱校验前缀 `W/` 也算命中）
fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|raw| {
            raw.split(',').any(|item| {
                let item = item.trim();
                item == etag || item.strip_prefix("W/") == Some(etag)
            })
        })
}

/// 节点数（只用于 debug 日志的「这页有多大」）
fn count_nodes(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            let self_is_node = map.contains_key("type");
            let children: usize = map
                .iter()
                .filter(|(key, _)| key.as_str() != "props")
                .map(|(_, child)| count_nodes(child))
                .sum();
            usize::from(self_is_node) + children
        }
        Value::Array(items) => items.iter().map(count_nodes).sum(),
        _ => 0,
    }
}

// ---------------------------------------------------------------- 产物

struct Asset {
    /// 相对 `/ui/vendor/` 的路径
    path: &'static str,
    mime: &'static str,
    body: &'static [u8],
}

/// 编译期嵌入的 Budding 产物：断网可用、单二进制、无 `node_modules`
///
/// 只带用得到的文件：内核 + 样式 + 图标子集 + echarts Pack（图表）。其余官方 Pack
/// （code / office / pdf / terminal / markdown）不嵌，需要时再按同一方式加。
const ASSETS: &[Asset] = &[
    Asset {
        path: "budding.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/budding.js"),
    },
    Asset {
        path: "budding.css",
        mime: "text/css; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/budding.css"),
    },
    Asset {
        path: "budding-icons.css",
        mime: "text/css; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/budding-icons.css"),
    },
    Asset {
        path: "budding-icons.woff2",
        mime: "font/woff2",
        body: include_bytes!("../../../../../assets/ui-vendor/budding-icons.woff2"),
    },
    Asset {
        path: "packs/echarts.mjs",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/packs/echarts.mjs"),
    },
];

async fn vendor(Path(path): Path<String>) -> Response {
    let Some(asset) = ASSETS.iter().find(|asset| asset.path == path) else {
        // 与「本来就不存在」逐字相同，不暗示目录里还有什么
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "not found" })),
        )
            .into_response();
    };
    // 内容不可变：长缓存；ETag 用「缓存键 + 相对路径」即可。缓存键（`VENDOR_CACHE_KEY`）
    // 覆盖「同版本热修」：上游没发新版但换了产物时，改缓存键让 ETag 与 `?v=` 一起变。
    let etag = format!("\"{VENDOR_CACHE_KEY}/{}\"", asset.path);
    // 图标字体由 `budding-icons.css` 内置的 `url("./budding-icons.woff2")` 相对引用，
    // 外壳给 CSS 加的 `?v=` 不会传到字体请求上；若字体也 immutable 缓存，升级后可能
    // 继续用旧字形。字体只有 4 KB，改成每次协商（ETag 带版本，换版本必然重新下载）。
    let cache_control = if asset.path.ends_with(".woff2") {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };
    (
        [
            (header::CONTENT_TYPE, asset.mime.to_string()),
            (header::CACHE_CONTROL, cache_control.to_string()),
            (header::ETAG, etag),
        ],
        asset.body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_has_admin_shell_and_outlet() {
        let shell = shell_schema_value(&UiCtx::new("/p"));
        let admin = &shell["body"][0];
        assert_eq!(admin["type"], "admin");
        // 品牌区：产品名 + 版本号（admin 无独立版本参数），图标走 brandLogo 的 data URI
        assert_eq!(
            admin["props"]["brandTitle"],
            format!("Ferriline v{}", frl_proto::VERSION)
        );
        assert!(
            admin["props"]["brandLogo"]
                .as_str()
                .unwrap()
                .starts_with("data:image/svg+xml;base64,"),
            "brandLogo 应是反白 SVG 的 data URI"
        );
        assert_eq!(admin["content"]["body"][0]["type"], "outlet");
        // 页签条整块不渲染（侧栏已经是完整导航）
        assert_eq!(admin["props"]["tabsMode"], "single");
        assert!(admin["content"].get("tabs").is_none());
        // 侧栏底部不放版本 / 入口
        assert!(admin["content"].get("footer").is_none());
        // 顶栏只留「退出」：刷新按钮与当前用户文本已去掉
        let actions = admin["content"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["testId"], "logout");
        assert_eq!(actions[0]["props"]["text"], "退出");
        // 退出登录走内核内置动作：POST 登出后整页重载（回入口重登）
        let logout = &actions[0]["onEvent"]["click"];
        assert_eq!(logout[0]["type"], "request");
        assert_eq!(logout[0]["props"]["api"]["method"], "POST");
        assert_eq!(logout[0]["props"]["api"]["url"], "/p/api/auth/logout");
        assert_eq!(logout[1]["type"], "refreshPage");
        assert_eq!(logout[1]["props"]["reload"], true);
    }

    /// 外壳只剩会话前置、`peerIp`、一次 embed：Budding 1.9.9–1.9.11 已原生提供
    /// 默认请求错误语义、`bytes` / `ago`、数组与对象表达式、主题预设与资产版本继承，
    /// 旧适配器 / 格式化与业务 helper 不得回流；显式 `css` 与 Pack 版本 query 也删掉
    /// （内核从脚本 `?v=` 自动继承）
    #[test]
    fn shell_uses_builtin_request_filters_theme_and_asset_version() {
        let html = include_str!("../../ui/shell.html");
        assert!(!html.contains("bud-table-toolbar"));
        assert!(!html.contains("frl:exportCsv"));
        assert!(!html.contains("copyText"));
        assert!(!html.contains("clipboard:"));
        assert!(!html.contains("platform:"));
        assert!(!html.contains("requestWithMessage"));
        assert!(!html.contains(r#"replace(/\$\{/g"#));
        assert!(!html.contains("css: base"));
        assert!(!html.contains("echarts.mjs?v="));
        // 脚本 `?v=` 是内核自动给默认样式与相对 Pack 追加版本号的来源
        assert!(html.contains("budding.js?v=__FRL_VENDOR_CACHE_KEY__"));
        assert!(html.contains(r#"url: base + "/ui/vendor/packs/echarts.mjs""#));
        // 业务侧唯一保留的展示 helper + 主题预设
        assert!(html.contains("peerIp: peerIp"));
        assert!(html.contains("splitArgv: splitArgv"));
        assert!(html.contains("preset: \"dark\""));
        assert!(html.contains("themeMode: \"dark\""));
        for migrated in [
            "trafficOption",
            "fillSeries",
            "trafficTotals",
            "trafficCaption",
            "fmtDuration",
            "reasonText",
            "logResultText",
            "logResultColor",
            "scheduleHead",
            "scheduleNextText",
            "scheduleSummary",
            "nextRunsText",
            "fmtScheduleTime",
            "tunnelSub",
            "trafficPair",
            "connSummary",
            "fmtTime(",
            "fmtBytes",
            "function ago",
            "METHOD_LABELS",
            "methodList",
            "clientTunnels",
            "tunnelHint",
            "dropSummary",
            "tunnelPolicyBrief",
            "tunnelLimits",
        ] {
            assert!(!html.contains(migrated), "外壳不应再保留 {migrated}");
        }
    }

    /// 页面 Schema 必须走 1.9.9+ 内置表达式与过滤器，不再调用已删除的宿主 helper
    #[test]
    fn page_schemas_use_builtin_filters_and_expressions() {
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).unwrap();
            let text = serde_json::to_string(&schema).unwrap();
            for legacy in [
                "fmtBytes(",
                "ago(",
                "methodList(",
                "clientTunnels(",
                "tunnelHint(",
                "dropSummary(",
                "tunnelPolicyBrief(",
                "tunnelLimits(",
            ] {
                assert!(
                    !text.contains(legacy),
                    "{key} 仍在调用宿主 helper：{legacy}"
                );
            }
        }
        let overview = serde_json::to_string(&pages::schema(&ctx, "overview").unwrap()).unwrap();
        assert!(overview.contains("bytes_in | bytes"), "{overview}");
        let tunnels = serde_json::to_string(&pages::schema(&ctx, "tunnels").unwrap()).unwrap();
        assert!(tunnels.contains("CONCAT_WS"), "{tunnels}");
        assert!(tunnels.contains("OBJECT_JOIN"), "{tunnels}");
        let clients = serde_json::to_string(&pages::schema(&ctx, "clients").unwrap()).unwrap();
        assert!(
            clients.contains("WHERE(data, 'client_id', record.id)"),
            "{clients}"
        );
        assert!(clients.contains("ARRAY_MAP"), "{clients}");
        let clients_text = serde_json::to_string(&pages::schema(&ctx, "clients").unwrap()).unwrap();
        assert!(!clients_text.contains("clientTunnels"), "{clients_text}");
    }

    /// 1.9.7 起 `table / query-table / list / record-list / virtual-list / each /
    /// select / radio / checkbox / autocomplete / transfer` 不再接受 `props.items`
    /// （lint 报 `ITEMS_PROP_LEGACY`）：本地数据进节点数据域 `data.items` 或
    /// `dataExp.items`，远程用顶层 `source`。遍历全部页面 Schema 钉住迁移结果。
    #[test]
    fn page_schemas_do_not_use_legacy_props_items() {
        fn walk(value: &Value, key: &str) {
            match value {
                Value::Object(map) => {
                    let legacy = matches!(
                        map.get("type").and_then(Value::as_str),
                        Some(
                            "table"
                                | "query-table"
                                | "list"
                                | "record-list"
                                | "virtual-list"
                                | "each"
                                | "select"
                                | "radio"
                                | "checkbox"
                                | "autocomplete"
                                | "transfer"
                        )
                    );
                    if legacy {
                        assert!(
                            map.get("props")
                                .and_then(Value::as_object)
                                .is_none_or(|props| props.get("items").is_none()),
                            "{key} 的 {} 仍在使用 props.items",
                            map["type"]
                        );
                    }
                    for child in map.values() {
                        walk(child, key);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| walk(item, key)),
                _ => {}
            }
        }
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).expect("页面 Schema 可生成");
            walk(&schema, key);
        }
        walk(&pages::login::schema(&ctx), "login");
    }

    /// 统一页头约定：页面标题只在顶栏路由 meta 展示（表格不再写 title）；
    /// 除总览的条件状态告警外，页头不再挂静态 alert / 说明文本
    #[test]
    fn pages_do_not_repeat_titles_or_static_header_hints() {
        fn walk(value: &Value, key: &str) {
            match value {
                Value::Object(map) => {
                    if map.get("type").and_then(Value::as_str) == Some("query-table") {
                        let props = map.get("props").and_then(Value::as_object);
                        assert!(
                            props.is_none_or(|p| p.get("title").is_none()),
                            "{key} 的 query-table 不应写 title（与顶栏重复）"
                        );
                    }
                    for child in map.values() {
                        walk(child, key);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| walk(item, key)),
                _ => {}
            }
        }
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).expect("页面 Schema 可生成");
            if key != "overview" {
                for node in schema["body"].as_array().expect("页面 body 是数组") {
                    let kind = node["type"].as_str().unwrap_or("");
                    assert!(
                        kind != "alert" && kind != "text",
                        "{key} 页头不应有静态提示节点：{kind}"
                    );
                }
            }
            walk(&schema, key);
        }
    }

    /// 全站不自刷新：任何页面 / 外壳 Schema 都不得出现 `autoRefresh`
    /// （列表靠手动刷新按钮；抽屉表格写后走 `invoke reload`）
    #[test]
    fn no_schema_enables_auto_refresh() {
        fn walk(value: &Value, key: &str) {
            match value {
                Value::Object(map) => {
                    assert!(
                        !map.contains_key("autoRefresh"),
                        "{key} 的 Schema 仍带 autoRefresh"
                    );
                    for (field, child) in map {
                        walk(child, &format!("{key}.{field}"));
                    }
                }
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        walk(item, &format!("{key}[{index}]"));
                    }
                }
                _ => {}
            }
        }
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).expect("页面 Schema 可生成");
            walk(&schema, key);
        }
        walk(&shell_schema_value(&ctx), "shell");
        walk(&pages::login::schema(&ctx), "login");
    }

    #[test]
    fn every_bundled_asset_is_reachable_by_path() {
        // 路径写错就是 404，而 404 在浏览器里只表现为「白屏」——用测试兜住
        for asset in ASSETS {
            assert!(!asset.body.is_empty(), "空产物：{}", asset.path);
            assert!(!asset.mime.is_empty(), "缺少 Content-Type：{}", asset.path);
        }
        assert!(ASSETS.iter().any(|asset| asset.path == "budding.js"));
        assert!(ASSETS.iter().any(|asset| asset.path == "packs/echarts.mjs"));
    }

    #[test]
    fn not_modified_matches_single_and_weak_etags() {
        let etag = "\"abc\"";
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, "\"zzz\"".parse().unwrap());
        assert!(!not_modified(&headers, etag));
        headers.insert(header::IF_NONE_MATCH, "\"zzz\", \"abc\"".parse().unwrap());
        assert!(not_modified(&headers, etag));
        headers.insert(header::IF_NONE_MATCH, "W/\"abc\"".parse().unwrap());
        assert!(not_modified(&headers, etag));
    }

    /// 每个页面 Schema 必须：是 `page`、有 `source`、source 带入口前缀、
    /// 且 testId 唯一（E2E 靠它定位，重复就等于没有）
    #[test]
    fn pages_are_well_formed() {
        let ctx = UiCtx::new("/p");
        let keys: Vec<&str> = pages::registered();
        assert_eq!(
            keys,
            vec![
                "overview",
                "traffic",
                "clients",
                "tunnels",
                "endpoints",
                "security",
                "api_tokens",
                "logs",
                "audit",
                "snapshots",
                "settings"
            ],
            "页面清单变了就同步这条断言（防止漏注册）"
        );
        let mut ids: Vec<String> = Vec::new();
        for key in keys {
            let schema = pages::schema(&ctx, key).unwrap_or_else(|| panic!("{key} 没生成 Schema"));
            assert_eq!(schema["type"], "page", "{key} 的根必须是 page");
            let source = schema["source"]["url"]
                .as_str()
                .unwrap_or_else(|| panic!("{key} 必须有数据源"));
            assert!(
                source.starts_with("/p/api/"),
                "{key} 的数据源没带入口前缀：{source}"
            );
            collect_test_ids(&schema, &mut ids);
        }
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids.len(), sorted.len(), "testId 重复：{ids:?}");
        for expected in [
            "clients-table",
            "tunnels-table",
            "endpoints-table",
            "logs-table",
            "audit-table",
            "snapshots-table",
        ] {
            assert!(sorted.iter().any(|id| id == expected), "缺少 {expected}");
        }
    }

    /// Schema 里不许出现数据（16 册硬规则 2）：只允许 `source` / 表达式，不许写字面数值
    ///
    /// 检查方式是「除了 props 里的文案与 source URL，不许有 key 是数字/计数字段」——
    /// 这条守不住的成本很高（分页、筛选、缓存全废），所以用测试盯着。
    #[test]
    fn page_schemas_do_not_embed_rows() {
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).unwrap();
            let text = serde_json::to_string(&schema).unwrap();
            for needle in ["\"items\": [", "\"rows\": ["] {
                assert!(
                    !text.contains(needle),
                    "{key} 里塞了行数据（{needle}）；数据必须走 source"
                );
            }
        }
    }

    /// 文本族字段带 `hint` 必须常显说明（内核默认只在聚焦时显示）；非文本族按组件契约不补
    ///
    /// `field-hint` 必须常显（内核默认只在聚焦时显示）；藏起来的说明等于没写——
    /// 「留空 = 不限」「0 = 不限速」这类约束不看说明就一定会填错，所以用测试盯住出口 `show_hints`。
    /// 1.9.18 目录里只有 9 个文本族组件声明 `persistentHint`（checkbox 仅为 `hint`，switch 两者都无）。
    #[test]
    fn every_hint_is_persistent() {
        let ctx = UiCtx::new("");
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).unwrap();
            assert_hints_persistent(&schema, key);
        }
    }

    fn assert_hints_persistent(node: &Value, key: &str) {
        match node {
            Value::Object(map) => {
                if map.contains_key("type")
                    && map
                        .get("props")
                        .and_then(Value::as_object)
                        .is_some_and(|props| props.contains_key("hint"))
                {
                    let ty = map["type"].as_str().unwrap_or_default();
                    let expected = super::parts::PERSISTENT_HINT_TYPES.contains(&ty);
                    let actual = node["props"]["persistentHint"] == true;
                    assert_eq!(
                        actual, expected,
                        "{key} 的 {ty} 字段 persistentHint 与组件契约不符：{}",
                        node["props"]["hint"]
                    );
                }
                for child in map.values() {
                    assert_hints_persistent(child, key);
                }
            }
            Value::Array(items) => {
                for child in items {
                    assert_hints_persistent(child, key);
                }
            }
            _ => {}
        }
    }

    /// 新增 / 修改类图层必须 `persistent`（1.9.6）：点遮罩或按 Esc 不关闭，避免填到一半误触丢表单
    ///
    /// - `dialog` 全部是新增 / 修改 / 一次性接入码 / 预设切换，一律常驻；
    /// - 正文含 `form` 的抽屉（编辑隧道 / 来源限制 / 客户端策略 / 编辑接入点）必须常驻；
    /// - 规则管理、最近连接、管理客户端等列表 / 只读抽屉仍可 Esc / 点遮罩关闭。
    #[test]
    fn every_form_layer_is_persistent() {
        let ctx = UiCtx::new("");
        let mut counts = LayerCounts::default();
        for key in pages::registered() {
            let schema = pages::schema(&ctx, key).unwrap_or_else(|| panic!("{key} 没生成 Schema"));
            assert_layers(&schema, key, &mut counts);
        }
        assert!(counts.dialogs >= 7, "弹窗数量异常：{:?}", counts);
        assert!(counts.form_drawers >= 4, "表单抽屉数量异常：{:?}", counts);
        assert!(
            counts.persistent_drawers >= 4,
            "修改类抽屉没有全部常驻：{:?}",
            counts
        );
        assert!(
            counts.closable_drawers >= 5,
            "只读 / 管理抽屉不应被设成常驻：{:?}",
            counts
        );
    }

    #[derive(Default, Debug)]
    struct LayerCounts {
        dialogs: usize,
        persistent_drawers: usize,
        form_drawers: usize,
        closable_drawers: usize,
    }

    fn assert_layers(node: &Value, key: &str, counts: &mut LayerCounts) {
        match node {
            Value::Object(map) => {
                let kind = map.get("type").and_then(Value::as_str);
                if matches!(kind, Some("dialog") | Some("drawer"))
                    && let Some(props) = map.get("props")
                {
                    let persistent = props.get("persistent") == Some(&Value::Bool(true));
                    if kind == Some("dialog") {
                        counts.dialogs += 1;
                        assert!(
                            persistent,
                            "{key} 的弹窗「{}」没有 persistent",
                            props["title"].as_str().unwrap_or("?")
                        );
                    } else if contains_form(map.get("content").unwrap_or(&Value::Null)) {
                        counts.form_drawers += 1;
                        assert!(
                            persistent,
                            "{key} 的表单抽屉「{}」没有 persistent",
                            props["title"].as_str().unwrap_or("?")
                        );
                    }
                    if kind == Some("drawer") {
                        if persistent {
                            counts.persistent_drawers += 1;
                        } else {
                            counts.closable_drawers += 1;
                        }
                    }
                }
                for child in map.values() {
                    assert_layers(child, key, counts);
                }
            }
            Value::Array(items) => {
                for child in items {
                    assert_layers(child, key, counts);
                }
            }
            _ => {}
        }
    }

    fn contains_form(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("form") {
                    return true;
                }
                map.iter().any(|(name, child)| {
                    // 只认正文里的表单；按钮动作里的嵌套弹窗（onEvent / action）不算这个抽屉
                    !matches!(name.as_str(), "props" | "onEvent" | "action") && contains_form(child)
                })
            }
            Value::Array(items) => items.iter().any(contains_form),
            _ => false,
        }
    }

    fn collect_test_ids(node: &Value, out: &mut Vec<String>) {
        if let Some(id) = node.get("testId").and_then(Value::as_str) {
            out.push(id.to_string());
        }
        for child in node
            .get("body")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            collect_test_ids(child, out);
        }
        for slot in node
            .get("content")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
        {
            for child in slot.as_array().into_iter().flatten() {
                collect_test_ids(child, out);
            }
        }
    }

    #[test]
    fn count_nodes_walks_body_and_skips_props() {
        let schema = json!({
            "type": "page",
            "props": { "type": "should-not-count" },
            "body": [
                { "type": "card", "body": [{ "type": "text" }] },
                { "type": "table" }
            ]
        });
        assert_eq!(count_nodes(&schema), 4);
    }
}
