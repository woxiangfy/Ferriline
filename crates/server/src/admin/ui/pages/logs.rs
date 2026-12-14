//! 连接日志页：最近的转发明细（只读 + 导出）。
//!
//! 结果三档（正常 / 失败 / 拒绝）由服务端给的 `result` 单值字段驱动：
//! `stage` 与 `error` 两个字段拼不出可筛选的列。
//!
//! 四态筛选（15 册 §5.3）下推给 SQL：radio 改选 → `setValue` 写进页面数据域 →
//! source 的 `reloadOn` 触发重取。「正常 / 失败」是 `stage = conn` 下 `error` 有无，
//! 「拒绝」才是 `stage = denied`；默认选中「正常」，因为拒绝记录是异常洪水，
//! 默认页被它刷满会让人以为隧道在正常服务。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{
    chip, clip_mono, clip_muted_if, filter_table, keyword_field, mono, muted, stack_w,
};

/// 与旧页一致：10s 自动刷新
const REFRESH_MS: u64 = 10_000;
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
            "body": mono("${'#' + record.tunnel_id}"),
        },
        {
            "key": "client_id",
            "label": "客户端",
            "width": 80,
            "body": mono("${'#' + record.client_id}"),
        },
        {
            "key": "remote",
            "label": "来源",
            "width": 170,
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
            // 三档文案与筛选值一一对应（筛选在上面的 radio 里，这里只管导出兜底）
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
                Node::from(filter_bar().build()),
                Node::from(tunnel_filter(ctx).build()),
                Node::from(muted(throttle_hint())),
                filter_table(
                    columns,
                    Some("还没有连接记录"),
                    vec![keyword_field("搜索来源 IP、隧道或错误")],
                )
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

    // URL 表达式里的筛选参数由 shell 的 logFilterQuery 生成（15 册 §5.3 的四态映射
    // + 本轮补齐的隧道下推）：radio / select 改选 → `setValue` 写进页面数据域 →
    // source 的 `reloadOn` 触发重取
    let url = format!("/api/logs/connections?limit={LIMIT}")
        + "${logFilterQuery(logFilter, tunnelFilter)}";
    Node::new("page")
        .source_with(json!({
            "url": ctx.url(&url),
            "autoRefresh": REFRESH_MS,
            // 两个筛选键任何一个变化都重取（reloadOn 接受数组，1.9.4 实测）
            "reloadOn": ["logFilter", "tunnelFilter"],
        }))
        .body(body)
        .build()
}

/// 结果四态筛选（全部 / 正常 / 失败 / 拒绝）
///
/// `change` 载荷 `{ value, item }` 展开进动作作用域；`setValue` 写页面数据域，
/// 既驱动 `reloadOn` 重取，也让 radio 的选中态（字段值回退链第一级是数据域同名
/// 标识符）跟着显示。
fn filter_bar() -> Node {
    Node::new("radio")
        .prop("name", "logFilter")
        .prop("label", "结果")
        .prop("inline", true)
        .prop("defaultValue", "ok")
        .prop("hideDetails", "auto")
        .prop(
            "items",
            json!([
                { "label": "正常", "value": "ok" },
                { "label": "失败", "value": "error" },
                { "label": "拒绝", "value": "denied" },
                { "label": "全部", "value": "all" },
            ]),
        )
        .on(
            "change",
            json!({ "actions": [
                { "type": "setValue", "props": { "target": "logFilter", "value": "${event.value}" } },
            ]}),
        )
        .test_id("logs-filter")
}

/// 隧道筛选下拉（补齐旧版工具栏的隧道过滤）：选项取 `/api/tunnels`，
/// 选值写进页面数据域 `tunnelFilter`，随 `reloadOn` 重取（服务端 SQL 下推）
fn tunnel_filter(ctx: &UiCtx) -> Node {
    Node::new("select")
        .prop("name", "tunnelFilter")
        .prop("label", "隧道")
        .prop("items", ctx.url("/api/tunnels"))
        .prop("itemTitle", "name")
        .prop("itemValue", "id")
        .prop("clearable", true)
        .prop("hideDetails", "auto")
        .prop("hint", "只看这条隧道的连接；清空 = 全部隧道")
        .on(
            "change",
            json!({ "actions": [
                { "type": "setValue", "props": { "target": "tunnelFilter", "value": "${event.value}" } },
            ]}),
        )
        .test_id("logs-tunnel-filter")
}

/// 节流口径提示（15 册 §12.5）：同一事件有两个数字，必须写清不然会被当成 bug
fn throttle_hint() -> &'static str {
    "拒绝记录按规则汇总：一行 = 一个 60s 窗口，行内次数是上一窗口的合并数；\
     指标里的 drops 是次数口径，两处数字不对应是正常的"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 卡片 body[0] 是筛选 radio
    fn filter(schema: &Value) -> &Value {
        &schema["body"][0]["body"][0]
    }

    fn source(schema: &Value) -> &Value {
        &schema["source"]
    }

    #[test]
    fn filter_defaults_to_ok_and_drives_the_source() {
        let schema = schema();
        let radio = filter(&schema);
        assert_eq!(radio["type"], "radio");
        assert_eq!(radio["props"]["name"], "logFilter");
        assert_eq!(radio["props"]["defaultValue"], "ok", "默认视图是「正常」");
        assert_eq!(radio["props"]["items"].as_array().unwrap().len(), 4);
        // 改选要写进页面数据域，reloadOn 才能感知
        let actions = &radio["onEvent"]["change"]["actions"];
        assert_eq!(actions[0]["type"], "setValue");
        assert_eq!(actions[0]["props"]["target"], "logFilter");
        // 隧道筛选：选项取 /api/tunnels，选值同样写数据域驱动重取
        let tunnel = &schema["body"][0]["body"][1];
        assert_eq!(tunnel["type"], "select");
        assert_eq!(tunnel["props"]["name"], "tunnelFilter");
        assert_eq!(tunnel["props"]["items"], "/api/tunnels");
        assert_eq!(tunnel["props"]["itemValue"], "id");
        let tunnel_actions = &tunnel["onEvent"]["change"]["actions"];
        assert_eq!(tunnel_actions[0]["props"]["target"], "tunnelFilter");
        // source 盯着两个筛选键重取；URL 是表达式（每轮渲染重算参数）
        assert_eq!(
            source(&schema)["reloadOn"],
            json!(["logFilter", "tunnelFilter"])
        );
        let url = source(&schema)["url"].as_str().unwrap();
        assert!(url.contains("limit=200"), "{url}");
        assert!(
            url.contains("logFilterQuery(logFilter, tunnelFilter)"),
            "{url}"
        );
    }

    #[test]
    fn result_column_maps_all_three_stages() {
        let schema = schema();
        // 卡片 body：[radio, 隧道下拉, 提示, 表格]
        let table = &schema["body"][0]["body"][3];
        // 本地关键字搜索（旧版工具栏的搜索框）：整行字符串包含匹配
        assert_eq!(table["type"], "query-table");
        let filter = serde_json::to_string(&table["content"]["filter"]).unwrap();
        assert!(filter.contains("\"name\":\"keywords\""), "缺关键字搜索框");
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
