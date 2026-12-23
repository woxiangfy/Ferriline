//! 连接日志页：最近的转发明细（只读 + 导出）。
//!
//! 结果三档（正常 / 失败 / 拒绝）由服务端给的 `result` 单值字段驱动：
//! `stage` 与 `error` 两个字段拼不出可筛选的列。
//!
//! 筛选与搜索走 `query-table` 的**表头弹窗**：结果 / 隧道 / 客户端是单值列（多选漏斗），
//! 来源列是搜索框（`keywords` 对整行字符串做包含匹配）；表格上方不放独立筛选条。
//! 隧道 / 客户端列按服务端随行给的 `tunnel_label` / `client_label` 展示与筛选
//! （`名字 (#id)`，已删除为 `#id（已删除）`）——动态实体不用列级静态 `mapping`。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{chip, clip_mono, clip_muted_if, query_table, refresh_button, stack_w};

/// 单次返回上限（前端分页 25）
const LIMIT: i64 = 200;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "started_at",
            "label": "时间",
            "width": 110,
            "body": text("${record.started_at | ago}").build(),
        },
        {
            "key": "tunnel_label",
            "label": "隧道",
            // 宽度按「名字 (#id)」预留；筛选候选自动取行内去重标签（无 mapping，
            // 名字是动态数据，不能进 Schema 静态字典）
            "width": 160,
            "filterable": true,
            "body": clip_mono("${record.tunnel_label}", 144),
        },
        {
            "key": "client_label",
            "label": "客户端",
            "width": 160,
            "filterable": true,
            "body": clip_mono("${record.client_label}", 144),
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
            "width": 200,
            // 表头漏斗按去重值多选；mapping 同时给选项文案与导出兜底
            "filterable": true,
            "mapping": { "ok": "正常", "error": "失败", "denied": "拒绝" },
            "body": stack_w(vec![
                chip(
                    "${record.result === 'error' ? '失败' : record.result === 'denied' ? '拒绝' : '正常'}",
                    "${record.result === 'error' ? 'error' : record.result === 'denied' ? 'warning' : 'success'}",
                ),
                // 失败 / 拒绝的原因放副行（结果列只展示原因文本）
                clip_muted_if("${record.error || ''}", 184, "${record.error}"),
            ], 184),
        }
    ]);

    // 页面标题与口径说明不再挂在页头（标题由顶栏路由 meta 承担，口径见 15 册文档）；
    // 工具栏只放刷新（`exportable` 的导出按钮由内核渲染在同一行头部工具条），不放统计摘要
    let body = vec![
        query_table(columns, Some("还没有连接记录"), vec![refresh_button()])
            .data_exp_items("${items}")
            .prop("pagination", true)
            .prop("perPage", 25)
            .prop("perPageOptions", json!([25, 50, 100]))
            // 导出走渲染器自带的能力：列定义即导出列，不必再写第二份 CSV 逻辑
            .prop("exportable", true)
            .prop("exportName", "connections.csv")
            .test_id("logs-table"),
    ];

    Node::new("page")
        // 不自刷新：手动点表格工具栏的「刷新」
        .source(ctx.url(&format!("/api/logs/connections?limit={LIMIT}")))
        .body(body)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 表格节点：页面头部不再有长提示，表格是 body[0]
    fn table(schema: &Value) -> &Value {
        &schema["body"][0]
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
        // 单值列走表头漏斗；隧道 / 客户端按服务端随行给的 label 字段去重筛选
        assert_eq!(by_key("tunnel_label")["filterable"], true);
        assert_eq!(by_key("client_label")["filterable"], true);
        assert_eq!(by_key("result")["filterable"], true);
        // 隧道 / 客户端不是固定枚举：不写 mapping，候选走行内去重标签
        assert!(by_key("tunnel_label").get("mapping").is_none());
        assert!(by_key("client_label").get("mapping").is_none());
        let tunnel_body = serde_json::to_string(&by_key("tunnel_label")["body"]).unwrap();
        assert!(tunnel_body.contains("record.tunnel_label"), "{tunnel_body}");
        let client_body = serde_json::to_string(&by_key("client_label")["body"]).unwrap();
        assert!(client_body.contains("record.client_label"), "{client_body}");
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
        // 失败 / 拒绝的原因在结果列的副行里
        let stack = result["body"]["body"].as_array().unwrap();
        assert_eq!(stack.len(), 2, "结果列要有原因副行");
        // 表格要可导出（CSV 与页面同列）；工具栏一行含导出
        assert_eq!(table["props"]["exportable"], true);
        assert!(table["props"].get("title").is_none());
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(
            toolbar.len(),
            1,
            "工具栏 = 刷新（导出按钮由内核并入同一行）"
        );
        assert_eq!(toolbar[0]["props"]["text"], "刷新");
    }
}
