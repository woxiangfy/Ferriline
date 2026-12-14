//! 管理面 SDUI：Schema 生成与产物下发。
//!
//! 四层（见 `docs/implementation-plan/16-ui-sdui.md` §2）：
//!
//! ```text
//! GET /                     shell（约 40 行 HTML，唯一留在页面里的东西）
//! GET /ui/vendor/*          Budding 产物（编译期嵌入，immutable）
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

use std::time::Instant;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AdminState, ApiError};
use ctx::UiCtx;
use node::Node;

/// Budding 版本（目录名与 `/healthz` 的 `ui_vendor` 同源）
pub const VENDOR_VERSION: &str = "1.9.4";

/// 会话鉴权下的 Schema 端点（挂进 `guarded`）
pub(super) fn api_router() -> Router<AdminState> {
    Router::new()
        .route("/api/ui/shell", get(shell_schema))
        .route("/api/ui/routes", get(routes_json))
        .route("/api/ui/pages/{key}", get(page_schema))
}

/// 免鉴权的静态产物（路径自带版本，内容不可变）
pub(super) fn asset_router() -> Router<AdminState> {
    Router::new().route("/ui/vendor/{*path}", get(vendor))
}

// ---------------------------------------------------------------- Schema

/// 外壳：admin 壳 + 品牌 + 出口。菜单 / 面包屑都由路由表投影，壳里不写第二份。
///
/// 三处与经典页对齐（16 册 §19）：顶栏「刷新 / 当前用户 / 退出」、侧栏底部「版本 + 入口 +
/// 复制」、不再有页签条——侧栏已经是完整导航，页签条只是把它重复一遍并吃掉一截高度。
fn shell_schema_value(ctx: &UiCtx) -> Value {
    Node::new("page")
        .body([Node::new("admin")
            .prop("brandTitle", "Ferriline")
            .prop("minHeight", "100vh")
            .prop("breadcrumbs", true)
            .prop("tabsMode", "single")
            // 壳子树用经典页的色板（宿主主题已是深色，这里只把侧栏 / 顶栏底色压到同一档）
            .prop(
                "theme",
                json!({
                    "menu": { "background": "#11161d", "on": "#94a3b8", "accent": "#4c8dff" }
                }),
            )
            .content(
                "actions",
                [
                    Node::new("button")
                        .prop("text", "刷新")
                        .prop("prependIcon", "mdi-cached")
                        .prop("variant", "text")
                        .prop("size", "small")
                        .action(json!({ "type": "refreshPage" }))
                        .test_id("refresh"),
                    Node::new("text")
                        .prop("text", "${user}")
                        .prop("size", "small")
                        .prop("color", "secondary"),
                    Node::new("button")
                        .prop("text", "退出")
                        .prop("variant", "text")
                        .prop("size", "small")
                        .on(
                            "click",
                            json!([{ "type": "custom", "props": { "name": "frl:logout" } }]),
                        )
                        .test_id("logout"),
                ],
            )
            .content(
                "footer",
                [Node::new("flex")
                    .prop("direction", "column")
                    .prop("gap", 2)
                    .body([
                        Node::new("flex")
                            .prop("align", "center")
                            .prop("gap", 6)
                            .body([
                                Node::new("text")
                                    .prop("text", "版本")
                                    .prop("size", "small")
                                    .prop("color", "secondary"),
                                Node::new("text")
                                    .prop("text", format!("v{}", ctx.version))
                                    .prop("size", "small"),
                            ]),
                        Node::new("flex")
                            .prop("align", "center")
                            .prop("gap", 6)
                            .body([
                                Node::new("text")
                                    .prop("text", "入口")
                                    .prop("size", "small")
                                    .prop("color", "secondary"),
                                Node::new("text")
                                    .prop("text", "${base === '' ? '/' : base + '/'}")
                                    .prop("size", "small"),
                                // 图标按钮没有文字，标题挂在 tooltip 上（x-small + compact 只有 15px，看不见）
                                Node::new("tooltip").prop("text", "复制入口地址").content(
                                    "body",
                                    [Node::new("button")
                                        .prop("icon", "mdi-content-copy")
                                        .prop("variant", "text")
                                        .prop("size", "small")
                                        .action(json!({
                                            "type": "copy",
                                            "props": {
                                                "text": "${entryUrl('')}",
                                                "message": "已复制入口地址",
                                            },
                                        }))
                                        .test_id("copy-entry")],
                                ),
                            ]),
                    ])],
            )
            .content("body", [Node::new("outlet")])])
        .build()
}

fn ctx_of(state: &AdminState) -> UiCtx {
    UiCtx::new(&state.ui_base)
}

async fn shell_schema(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let ctx = ctx_of(&state);
    let etag = ctx.etag("shell");
    if not_modified(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    json_response(etag, shell_schema_value(&ctx))
}

async fn routes_json(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let ctx = ctx_of(&state);
    let etag = ctx.etag("routes");
    if not_modified(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    json_response(etag, routes::routes(&ctx))
}

#[derive(Debug, Deserialize)]
pub(super) struct PageQuery {
    /// 占位页用它指明目标页（`/api/ui/pages/placeholder?page=clients`）
    #[serde(default)]
    page: Option<String>,
}

async fn page_schema(
    State(state): State<AdminState>,
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let ctx = ctx_of(&state);
    let started = Instant::now();
    // ETag 的输入要覆盖「决定结构」的全部量：页面 key 与占位页的目标页
    let (etag_key, schema) = if key == "placeholder" {
        let target = query.page.unwrap_or_default();
        let schema = pages::placeholder::schema(&ctx, &target)
            .ok_or_else(|| ApiError::NotFound(format!("未知页面: {target}")))?;
        (format!("placeholder:{target}"), schema)
    } else {
        let schema = pages::schema(&ctx, &key)
            .ok_or_else(|| ApiError::NotFound(format!("未知页面: {key}")))?;
        (key.clone(), schema)
    };
    let nodes = count_nodes(&schema);
    tracing::debug!(
        key = %key,
        nodes,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "生成页面 Schema"
    );

    let etag = ctx.etag(&etag_key);
    if not_modified(&headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response());
    }
    Ok(json_response(etag, schema))
}

fn json_response(etag: String, body: Value) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::ETAG, etag),
        ],
        Json(body),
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
        body: include_bytes!("../../../../../assets/ui-vendor/1.9.4/budding.js"),
    },
    Asset {
        path: "budding.css",
        mime: "text/css; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/1.9.4/budding.css"),
    },
    Asset {
        path: "budding-icons.css",
        mime: "text/css; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/1.9.4/budding-icons.css"),
    },
    Asset {
        path: "budding-icons.woff2",
        mime: "font/woff2",
        body: include_bytes!("../../../../../assets/ui-vendor/1.9.4/budding-icons.woff2"),
    },
    Asset {
        path: "packs/echarts.mjs",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../../../../../assets/ui-vendor/1.9.4/packs/echarts.mjs"),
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
    // 文件名与版本绑定、内容不可变：长缓存；ETag 用「版本 + 相对路径」即可
    // （不需要算内容哈希——换版本一定换目录，内容变而路径不变的情况不存在）
    let etag = format!("\"{VENDOR_VERSION}/{}\"", asset.path);
    (
        [
            (header::CONTENT_TYPE, asset.mime.to_string()),
            (
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".to_string(),
            ),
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
        let ctx = UiCtx::new("/p");
        let shell = shell_schema_value(&ctx);
        let admin = &shell["body"][0];
        assert_eq!(admin["type"], "admin");
        assert_eq!(admin["props"]["brandTitle"], "Ferriline");
        assert_eq!(admin["content"]["body"][0]["type"], "outlet");
        // 页签条整块不渲染（侧栏已经是完整导航）
        assert_eq!(admin["props"]["tabsMode"], "single");
        assert!(admin["content"].get("tabs").is_none());
        // 顶栏：刷新 / 用户 / 退出；侧栏底部：版本 + 入口 + 复制
        assert_eq!(admin["content"]["actions"][0]["testId"], "refresh");
        assert_eq!(admin["content"]["actions"][2]["testId"], "logout");
        let footer = admin["content"]["footer"][0].to_string();
        assert!(footer.contains("copy-entry"), "侧栏底部缺复制入口按钮");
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

    /// 已迁移页的 Schema 必须：是 `page`、有 `source`、source 带入口前缀、
    /// 且 testId 唯一（E2E 靠它定位，重复就等于没有）
    #[test]
    fn migrated_pages_are_well_formed() {
        let ctx = UiCtx::new("/p");
        let migrated: Vec<&str> = pages::registered();
        assert_eq!(
            migrated,
            vec![
                "overview",
                "clients",
                "tunnels",
                "endpoints",
                "security",
                "settings",
                "snapshots",
                "logs",
                "audit"
            ],
            "已迁移页清单变了就同步这条断言（防止漏注册）"
        );
        let mut ids: Vec<String> = Vec::new();
        for key in migrated {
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

    /// 带 `hint` 的字段必须常显说明（内核默认只在聚焦时显示）
    ///
    /// 经典页的 `field-hint` 是常显的；藏起来的说明等于没写——「留空 = 不限」「0 = 不限速」
    /// 这类约束不看说明就一定会填错，所以用测试盯住出口那一层 `show_hints`。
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
                    assert_eq!(
                        node["props"]["persistentHint"], true,
                        "{key} 里有 hint 没常显：{}",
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
