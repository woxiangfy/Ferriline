//! 审计页：管理面操作留痕（只读 + 导出）。
//!
//! 筛选与搜索走 `query-table` 的**表头弹窗**（用户要求）：操作者 / 动作是多选漏斗，
//! 对象 / 详情 / 来源 IP 是表头搜索框，不再占用表格上方一整行。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{clip, clip_mono, mono, muted, query_table, refresh_button};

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

    let body = vec![
        // 原卡片 subtitle 的口径说明改挂表格上方一行
        Node::from(muted("接入码与 token 明文不会写入审计记录")),
        // 不再套 card（卡片会再画一圈边框）：标题用表格自带 title，摘要进工具栏
        query_table(
            columns,
            Some("还没有审计记录"),
            vec![
                Node::from(muted("${auditSummary(items)}")),
                refresh_button(),
            ],
        )
        .prop("title", "审计记录")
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
        let table = &schema["body"][1];
        assert_eq!(table["type"], "query-table");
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
