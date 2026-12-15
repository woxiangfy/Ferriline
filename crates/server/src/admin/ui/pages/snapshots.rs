//! 配置快照页：变更历史 + 差异预览 + 回滚。
//!
//! 上一版只有列表（差异与回滚留到「P2」），但页面副标题写着「精确回滚」——承诺了却做不到。
//! 现在补齐：差异由服务端算好给行（`GET /api/config/snapshots/{revision}/diff`，与旧页
//! `diffBundle` 同口径），页面只负责展示与二次确认；回滚走既有的 `POST /api/config/rollback`。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chain_button, clip, clip_mono, clip_muted_if, confirm, dismiss_layers, drawer_w, mono, muted,
    query_table, refresh_button, row_actions, row_button, stack_w, status, table,
};

const LIMIT: i64 = 100;

pub fn schema(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "revision",
            "label": "版本",
            "width": 100,
            "body": stack_w(vec![
                clip_mono("${'#' + record.revision}", 84),
                clip_muted_if("当前", 84, "${record.revision === current}"),
            ], 84),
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
            // 表头漏斗按去重值多选
            "filterable": true,
            "body": clip("${record.actor || '-'}", 114),
        },
        {
            "key": "reason",
            "label": "原因",
            // 宽度写足：表格是自动布局，没给宽度的那一列会和「操作」列平分剩余空间
            // （实测「操作」被撑到 449px），按钮被拉得老远
            "width": 460,
            "filterable": true,
            // mapping 同时给筛选候选与文案；body 只负责把英文键翻成中文
            "mapping": {
                "tunnels": "隧道变更", "clients": "客户端变更", "settings": "设置变更",
                "policy": "策略变更", "endpoints": "接入点变更", "rollback": "回滚",
                "import": "配置导入", "system": "系统"
            },
            // 这一列不设宽度上限：理由文案很短，让它吃掉剩余宽度，而不是灌进「操作」列
            "body": text("${reasonText(record.reason)}").build(),
        },
        {
            "key": "bytes",
            "label": "大小",
            "width": 100,
            "align": "end",
            "body": mono("${fmtBytes(record.bytes)}"),
        }
    ]);

    let body = vec![
        Node::new("alert")
            .prop("type", "info")
            .prop("variant", "tonal")
            .prop("density", "compact")
            .prop(
                "text",
                "${'每次配置变更（隧道、客户端、策略、设置）都会自动留一份快照，保留最近 ' + keep + ' 份 / ' + retention_days + ' 天。当前版本 #' + current + '。'}",
            )
            .test_id("snapshots-note"),
        // 与旧页同一条警示：回滚是精确恢复，先看差异再回滚
        Node::new("alert")
            .prop("type", "warning")
            .prop("variant", "tonal")
            .prop("density", "compact")
            .prop(
                "text",
                "回滚是精确恢复：快照里没有的隧道会被删除；客户端只更新不删除（删客户端会连带作废接入码）。\
                 回滚本身也会产生一条新快照，所以「回滚的回滚」可用。回滚前请先看差异。",
            )
            .test_id("snapshots-warn"),
        // 不再套 card（卡片会再画一圈边框）：标题用表格自带 title，摘要进工具栏
        query_table(
            columns,
            Some("还没有配置快照"),
            vec![
                Node::from(muted("${items.length + ' 条'}")),
                refresh_button(),
            ],
        )
        // 版本列的表头弹窗给区间筛（版本号是单调递增的整数）
        .prop("title", "历史版本")
        .prop("filters", json!({ "revision": "number-range" }))
        .prop("items", "${items}")
        .content("rowActions", [row_actions_cell(ctx)])
        .test_id("snapshots-table"),
    ];

    Node::new("page")
        .source(ctx.url(&format!("/api/config/snapshots?limit={LIMIT}")))
        .body(body)
        .build()
}

/// 行操作：查看差异 / 回滚（当前版本没有回滚按钮——回滚到自己等于没回滚）
fn row_actions_cell(ctx: &UiCtx) -> Node {
    row_actions(vec![
        row_button("查看差异", json!([diff_action(ctx)])),
        row_button("回滚", rollback_chain(ctx))
            .prop("color", "error")
            .visible_on("${record.revision !== current}"),
    ])
}

/// 差异预览抽屉：服务端算好的「回滚到这一版会发生什么」
fn diff_action(ctx: &UiCtx) -> Value {
    let columns = json!([
        {
            "key": "change",
            "label": "变更",
            "width": 96,
            "mapping": { "added": "加回", "removed": "删除", "changed": "修改" },
            "body": status("${record.change}", json!({
                "added": { "text": "加回", "color": "success" },
                "removed": { "text": "删除", "color": "error" },
                "changed": { "text": "修改", "color": "warning" }
            })),
        },
        {
            "key": "kind",
            "label": "类型",
            "width": 76,
        },
        {
            "key": "name",
            "label": "对象",
            "width": 210,
            "body": clip_mono("${record.name}", 194),
        },
        {
            "key": "detail",
            "label": "当前 → 快照",
            "body": text("${record.detail || '-'}").prop("size", "small").build(),
        }
    ]);
    drawer_w(
        "回滚差异预览",
        760,
        json!({ "record": "${record}" }),
        vec![
            Node::new("card")
                .prop("title", "${'回滚到 #' + record.revision + ' 会发生什么'}")
                .prop(
                    "subtitle",
                    "${'快照 #' + record.revision + '（' + ago(record.created_at) + ' · ' + (record.actor || '-') + ' · ' + reasonText(record.reason) + '）对比当前配置 #' + current}",
                )
                .source_with(json!({
                    "url": ctx.url("/api/config/snapshots/${record.revision}/diff"),
                }))
                .body([table(columns, Some("与当前配置完全一致，回滚不会有任何变化"))
                    .prop("items", "${items}")
                    .test_id("snapshot-diff-table")]),
        ],
        vec![
            // 从抽屉里发起：确认框叠在抽屉上，完成后两层一起关
            chain_button("回滚到这一版", rollback_chain(ctx))
                .prop("color", "error")
                .visible_on("${record.revision !== current}"),
        ],
    )
}

/// 回滚：确认 → POST → 关掉确认框（及它下面的抽屉）并刷新
fn rollback_chain(ctx: &UiCtx) -> Value {
    json!([
        confirm(
            "回滚到这一版？",
            "回滚是精确恢复：快照里没有的隧道会被删除；客户端只更新不删除。\
             回滚本身也会产生一条新快照，所以「回滚的回滚」可用。",
            "回滚",
            "error",
        ),
        {
            "type": "request",
            "props": {
                "api": {
                    "method": "POST",
                    "url": ctx.url("/api/config/rollback"),
                    "data": { "revision": "${record.revision}" },
                },
                "messages": { "success": "已回滚到 #${record.revision}" },
            },
        },
        dismiss_layers(2),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    fn row_buttons(schema: &Value) -> Vec<Value> {
        // body = [说明, 警告, 表格]（表格不再套 card）
        schema["body"][2]["content"]["rowActions"][0]["body"]
            .as_array()
            .expect("表格 rowActions 里有一排按钮")
            .clone()
    }

    fn chain(button: &Value) -> Vec<Value> {
        button["onEvent"]["click"]["actions"]
            .as_array()
            .unwrap_or_else(|| panic!("按钮没有动作链：{}", button["props"]["text"]))
            .clone()
    }

    #[test]
    fn rows_offer_diff_and_guarded_rollback() {
        let schema = schema();
        let buttons = row_buttons(&schema);
        let labels: Vec<&str> = buttons
            .iter()
            .map(|b| b["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["查看差异", "回滚"]);
        // 当前版本没有回滚按钮
        assert_eq!(buttons[1]["visibleOn"], "${record.revision !== current}");
    }

    #[test]
    fn diff_drawer_reads_the_server_side_diff() {
        let action = &chain(&row_buttons(&schema())[0])[0];
        assert_eq!(action["type"], "drawer");
        let card = &action["content"]["body"][0];
        assert_eq!(
            card["source"]["url"],
            "/api/config/snapshots/${record.revision}/diff"
        );
        let columns = card["body"][0]["props"]["columns"].as_array().unwrap();
        assert!(columns.iter().any(|c| c["key"] == "change"));
        assert!(columns.iter().any(|c| c["key"] == "detail"));
    }

    #[test]
    fn rollback_is_confirmed_and_posts_the_revision() {
        let chain = chain(&row_buttons(&schema())[1]);
        assert_eq!(chain[0]["type"], "confirm");
        assert_eq!(chain[0]["props"]["color"], "error");
        assert_eq!(chain[1]["props"]["api"]["method"], "POST");
        assert_eq!(chain[1]["props"]["api"]["url"], "/api/config/rollback");
        assert_eq!(
            chain[1]["props"]["api"]["data"]["revision"],
            "${record.revision}"
        );
        // 确认框（以及它下面的抽屉）一起关 + 刷新
        let closing = chain[2]["props"]["actions"].as_array().unwrap();
        assert_eq!(closing.len(), 3);
        assert_eq!(closing[2]["type"], "refreshPage");
    }
}
