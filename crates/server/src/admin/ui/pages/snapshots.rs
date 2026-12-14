//! 配置快照页：变更历史（只读）。
//!
//! 差异预览与回滚属 P2（要 POST + 二次确认）；P1 把「有哪些版本、谁改的、为什么」摆清楚。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{mono, muted, stack, table};

const LIMIT: i64 = 100;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "revision",
            "label": "版本",
            "width": 100,
            "body": stack(vec![
                mono("${'#' + record.revision}"),
                muted("${record.revision === current ? '当前' : ''}"),
            ]),
        },
        {
            "key": "created_at",
            "label": "时间",
            "width": 110,
            "body": text("${ago(record.created_at)}").build(),
        },
        {
            "key": "actor",
            "label": "操作者",
            "width": 130,
            "body": mono("${record.actor || '-'}"),
        },
        {
            "key": "reason",
            "label": "原因",
            "filterable": true,
            // mapping 同时给筛选候选与文案；body 只负责把英文键翻成中文
            "mapping": {
                "tunnels": "隧道变更", "clients": "客户端变更", "settings": "设置变更",
                "policy": "策略变更", "endpoints": "接入点变更", "rollback": "回滚",
                "import": "配置导入", "system": "系统"
            },
            "body": text("${reasonText(record.reason)}").build(),
        },
        {
            "key": "bytes",
            "label": "大小",
            "width": 100,
            "align": "end",
            "body": text("${fmtBytes(record.bytes)}").build(),
        }
    ]);

    let body = vec![
        Node::new("alert")
            .prop("type", "info")
            .prop("variant", "tonal")
            .prop(
                "text",
                "${'每次配置变更（隧道、客户端、策略、设置）都会自动留一份快照，保留最近 ' + keep + ' 份 / ' + retention_days + ' 天。当前版本 #' + current + '。'}",
            )
            .test_id("snapshots-note"),
        Node::new("card")
            .prop("title", "历史版本")
            .prop("subtitle", "${items.length + ' 条'}")
            .body([table(columns, Some("还没有配置快照")).prop("items", "${items}")])
            .test_id("snapshots-table"),
    ];

    Node::new("page")
        .source(ctx.url(&format!("/api/config/snapshots?limit={LIMIT}")))
        .body(body)
        .build()
}
