//! 审计页：管理面操作留痕（只读 + 导出）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{clip, clip_mono, filter_table, keyword_field, mono};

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
            "width": 170,
            // 动作是天然的单值字段：列漏斗保留（旧版是「动作」下拉，这里等值筛选）
            "filterable": true,
            "body": clip_mono("${record.action}", 154),
        },
        {
            "key": "target",
            "label": "对象",
            "width": 200,
            "body": clip("${record.target || '-'}", 184),
        },
        {
            "key": "detail",
            "label": "详情",
            "body": text("${record.detail || ''}").prop("size", "small").build(),
        },
        {
            "key": "ip",
            "label": "来源 IP",
            "width": 130,
            "body": clip_mono("${peerIp(record.ip) || '-'}", 114),
        }
    ]);

    let body = vec![
        Node::new("card")
            .prop("title", "审计记录")
            .prop("subtitle", "${auditSummary(items)}")
            .body([filter_table(
                columns,
                Some("还没有审计记录"),
                vec![keyword_field("搜索操作者、动作、对象或详情")],
            )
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
