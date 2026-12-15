//! 连接日志页：最近的转发明细（只读 + 导出）。
//!
//! 结果三档（正常 / 失败 / 拒绝）由服务端给的 `result` 单值字段驱动：
//! `stage` 与 `error` 两个字段拼不出可筛选的列。
//!
//! 筛选与搜索走 `query-table` 的**表头弹窗**（用户要求）：结果 / 隧道 / 客户端是单值列，
//! 表头漏斗点开是多选；来源列点开是搜索框（`keywords` 对整行字符串做包含匹配）。
//! 不再在表格上方放一个独立筛选条——那一行会吃掉首屏高度，而日志是高频页面。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chip, clip_mono, clip_muted_if, mono, muted, query_table, refresh_button, stack_w,
};

/// 一次取多少条（旧页 200，前端分页 25）
const LIMIT: i64 = 200;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "started_at",
            "label": "时间",
            "width": 110,
            "body": text("${ago(record.started_at)}").build(),
        },
        {
            "key": "tunnel_id",
            "label": "隧道",
            "width": 80,
            "filterable": true,
            "body": mono("${'#' + record.tunnel_id}"),
        },
        {
            "key": "client_id",
            "label": "客户端",
            "width": 80,
            "filterable": true,
            "body": mono("${'#' + record.client_id}"),
        },
        {
            "key": "remote",
            "label": "来源",
            "width": 170,
            // 表头弹出搜索框：来源 IP 与失败原因各一个包含匹配
            // （字段名必须是行字段——`keywords` 的整行包含只在内核的筛选条路径生效）
            "searchable": {
                "type": "flex",
                "props": { "direction": "column", "gap": 8 },
                "body": [
                    {
                        "type": "input-text",
                        "props": {
                            "name": "remote",
                            "label": "来源包含",
                            "prependInnerIcon": "mdi-magnify",
                            "density": "compact",
                            "clearable": true,
                            "hideDetails": true
                        }
                    },
                    {
                        "type": "input-text",
                        "props": {
                            "name": "error",
                            "label": "错误信息包含",
                            "prependInnerIcon": "mdi-magnify",
                            "density": "compact",
                            "clearable": true,
                            "hideDetails": true
                        }
                    }
                ]
            },
            "body": clip_mono("${record.remote}", 154),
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
            "width": 200,
            // 表头漏斗按去重值多选；mapping 同时给选项文案与导出兜底
            "filterable": true,
            "mapping": { "ok": "正常", "error": "失败", "denied": "拒绝" },
            "body": stack_w(vec![
                chip("${logResultText(record)}", "${logResultColor(record)}"),
                // 失败 / 拒绝的原因放副行（旧版结果列里就是原因文本本身）
                clip_muted_if("${record.error || ''}", 184, "${record.error}"),
            ], 184),
        }
    ]);

    let body = vec![
        Node::new("card")
            .prop("title", "连接日志")
            .prop("subtitle", "${logsSummary(items)}")
            .body([
                Node::from(muted(throttle_hint())),
                query_table(columns, Some("还没有连接记录"), vec![refresh_button()])
                    .prop("items", "${items}")
                    .prop("pagination", true)
                    .prop("perPage", 25)
                    .prop("perPageOptions", json!([25, 50, 100]))
                    // 导出走渲染器自带的能力：列定义即导出列，不必再写第二份 CSV 逻辑
                    .prop("exportable", true)
                    .prop("exportName", "connections.csv"),
            ])
            .test_id("logs-table"),
    ];

    Node::new("page")
        // 不自刷新（用户要求）：手动点表格工具栏的「刷新」
        .source(ctx.url(&format!("/api/logs/connections?limit={LIMIT}")))
        .body(body)
        .build()
}

/// 节流口径提示（15 册 §12.5）：同一事件有两个数字，必须写清不然会被当成 bug
///
/// 同时把「为什么看不到拒绝记录」的两个前提写在页面上：拒绝入表默认关，
/// fail2ban 拦截发生在知道隧道之前、不进这张表。
fn throttle_hint() -> &'static str {
    "拒绝记录按规则汇总：一行 = 一个 60s 窗口，行内次数是上一窗口的合并数；\
     指标里的 drops 是次数口径，两处数字不对应是正常的。\
     拒绝入表默认关（设置 · 拒绝连接入表，隧道可单独强制）；\
     fail2ban 封禁拦截不在本表，看服务端日志或 /api/metrics 的 blocked_conns"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 表格节点：卡片 body[1]（body[0] 是节流提示）
    fn table(schema: &Value) -> &Value {
        &schema["body"][0]["body"][1]
    }

    #[test]
    fn table_uses_header_popup_filters_instead_of_a_filter_bar() {
        let schema = schema();
        let table = table(&schema);
        assert_eq!(table["type"], "query-table");
        // 不再有 content.filter 筛选区
        assert!(table["content"].get("filter").is_none(), "筛选条已移除");
        let columns = table["props"]["columns"].as_array().unwrap();
        let by_key = |key: &str| columns.iter().find(|c| c["key"] == key).unwrap();
        // 单值列走表头漏斗
        assert_eq!(by_key("tunnel_id")["filterable"], true);
        assert_eq!(by_key("client_id")["filterable"], true);
        assert_eq!(by_key("result")["filterable"], true);
        // 来源列的表头弹窗是两个搜索框（来源 / 错误原因）
        let search = serde_json::to_string(&by_key("remote")["searchable"]).unwrap();
        assert!(search.contains("\"name\":\"remote\""), "{search}");
        assert!(search.contains("\"name\":\"error\""), "{search}");
        // source 不再带服务端筛选参数
        let url = schema["source"]["url"].as_str().unwrap();
        assert!(url.contains("limit=200"), "{url}");
        assert!(!url.contains("logFilterQuery"), "{url}");
    }

    #[test]
    fn result_column_maps_all_three_stages() {
        let schema = schema();
        let table = table(&schema);
        let columns = table["props"]["columns"].as_array().unwrap();
        let result = columns
            .iter()
            .find(|c| c["key"] == "result")
            .expect("结果列存在");
        assert_eq!(result["mapping"]["denied"], "拒绝");
        // 失败 / 拒绝的原因在结果列的副行里（与旧版一致）
        let stack = result["body"]["body"].as_array().unwrap();
        assert_eq!(stack.len(), 2, "结果列要有原因副行");
        // 表格要可导出（旧页口径：CSV 与页面同列）
        assert_eq!(table["props"]["exportable"], true);
    }
}
