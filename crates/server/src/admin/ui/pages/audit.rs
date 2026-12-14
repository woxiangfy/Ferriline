//! 审计页：管理面操作留痕（只读 + 导出）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{mono, table};

/// 旧页 300 条、前端分页 25
const LIMIT: i64 = 300;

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
            "body": mono("${record.actor}"),
        },
        {
            "key": "action",
            "label": "动作",
            "width": 160,
            // 动作是天然的单值字段，漏斗候选取当前行去重值即可
            "filterable": true,
            "body": mono("${record.action}"),
        },
        {
            "key": "target",
            "label": "对象",
            "body": text("${record.target || '-'}").build(),
        },
        {
            "key": "detail",
            "label": "详情",
            "body": text("${record.detail || ''}").prop("size", "small").build(),
        },
        {
            "key": "ip",
            "label": "来源 IP",
            "width": 150,
            "body": mono("${peerIp(record.ip) || '-'}"),
        }
    ]);

    let body = vec![
        Node::new("card")
            .prop("title", "审计")
            .prop("subtitle", "${auditSummary(items)}")
            .body([table(columns, Some("还没有审计记录"))
                .prop("items", "${items}")
                .prop("pagination", true)
                .prop("perPage", 25)
                .prop("perPageOptions", json!([25, 50, 100]))
                .prop("exportable", true)
                .prop("exportName", "audit.csv")])
            .test_id("audit-table"),
    ];

    Node::new("page")
        .source(ctx.url(&format!("/api/audit?limit={LIMIT}")))
        .body(body)
        .build()
}
