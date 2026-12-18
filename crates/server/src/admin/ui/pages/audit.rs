//! 审计页：管理面操作留痕（只读 + 导出）。
//!
//! 筛选与搜索走 `query-table` 的**表头弹窗**（用户要求）：操作者 / 动作是多选漏斗，
//! 对象 / 详情 / 来源 IP 是表头搜索框，不再占用表格上方一整行。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    clip, clip_mono, export_button, mono, muted, query_table, refresh_button,
};

/// 旧页 300 条、前端分页 25
const LIMIT: i64 = 300;

/// 表头弹窗里的搜索框（字段名按行字段做包含匹配）
fn header_search(name: &str, label: &str) -> Value {
    json!({
        "type": "input-text",
        "props": {
            "name": name,
            "label": label,
            "prependInnerIcon": "mdi-magnify",
            "density": "compact",
            "clearable": true,
            "hideDetails": true
        }
    })
}

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "at",
            "label": "时间",
            "width": 110,
            "body": text("${ago(record.at)}").build(),
        },
        {
            "key": "actor",
            "label": "操作者",
            "width": 130,
            "filterable": true,
            "body": mono("${record.actor}"),
        },
        {
            "key": "action",
            "label": "动作",
            "width": 170,
            // 动作是天然的单值字段：表头漏斗按去重值多选
            "filterable": true,
            "body": clip_mono("${record.action}", 154),
        },
        {
            "key": "target",
            "label": "对象",
            "width": 200,
            "searchable": header_search("target", "对象包含"),
            "body": clip("${record.target || '-'}", 184),
        },
        {
            "key": "detail",
            "label": "详情",
            // 字段名必须是行字段（`keywords` 的整行包含只在旧的筛选条路径生效）
            "searchable": header_search("detail", "详情包含"),
            "body": text("${record.detail || ''}").prop("size", "small").build(),
        },
        {
            "key": "ip",
            "label": "来源 IP",
            "width": 130,
            "searchable": header_search("ip", "来源 IP 包含"),
            "body": clip_mono("${peerIp(record.ip) || '-'}", 114),
        }
    ]);

    // 页面标题与说明由顶栏（路由 meta）承担，页内不再重复标题与静态提示；
    // 工具栏一行：摘要 · 刷新 · 导出 CSV
    let body = vec![
        query_table(
            columns,
            Some("还没有审计记录"),
            vec![
                Node::from(muted("${auditSummary(items)}")),
                refresh_button(),
                export_button(),
            ],
        )
        .prop("items", "${items}")
        .prop("pagination", true)
        .prop("perPage", 25)
        .prop("perPageOptions", json!([25, 50, 100]))
        .prop("exportable", true)
        .prop("exportName", "audit.csv")
        .test_id("audit-table"),
    ];

    Node::new("page")
        .source(ctx.url(&format!("/api/audit?limit={LIMIT}")))
        .body(body)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    #[test]
    fn table_uses_header_popup_filters_instead_of_a_filter_bar() {
        let schema = schema();
        let table = &schema["body"][0];
        assert_eq!(table["type"], "query-table");
        // 页内不重复标题、不挂静态提示：页面标题由顶栏路由 meta 展示
        assert!(
            table["props"].get("title").is_none(),
            "表格自带标题会与顶栏重复"
        );
        assert!(!schema.to_string().contains("明文不会写入审计记录"));
        // 工具栏一行：摘要 + 刷新 + 导出（内核单独的导出行已收起）
        let toolbar = table["content"]["toolbar"].as_array().unwrap();
        assert_eq!(toolbar.len(), 3);
        let export = serde_json::to_string(&toolbar[2]).unwrap();
        assert!(export.contains("导出 CSV"), "{export}");
        assert!(export.contains("frl:exportCsv"), "{export}");
        assert!(table["content"].get("filter").is_none(), "筛选条已移除");
        let columns = table["props"]["columns"].as_array().unwrap();
        let by_key = |key: &str| columns.iter().find(|c| c["key"] == key).unwrap();
        assert_eq!(by_key("actor")["filterable"], true);
        assert_eq!(by_key("action")["filterable"], true);
        // 自由文本搜索在表头弹窗里
        for key in ["target", "detail", "ip"] {
            assert_eq!(by_key(key)["searchable"]["type"], "input-text");
        }
        assert_eq!(table["props"]["exportable"], true);
    }
}
