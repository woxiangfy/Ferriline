//! 流量页 Schema：时间范围预设 + 隧道筛选 + 历史流量曲线（入向 / 出向）。
//!
//! - 范围预设按秒写入页面数据域 `range`，隧道下拉写 `tunnelId`；页面 `source`
//!   的 URL 与 `reloadOn` 都盯着这两个键，改选即重取 `/api/stats/traffic`；
//! - 档位（分钟 / 小时 / 天）由服务端按范围自动选择，并返回 `axis`（IEC 单位与缩放
//!   后的绘图值），Schema 里只做声明式绑定，不写数据；
//! - 曲线 option 由总览与本页共用，单位随窗口峰值自适应。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::refresh_button;

/// 默认时间范围：最近 24 小时（秒）
const DEFAULT_RANGE_SECS: i64 = 86_400;
/// 曲线最大点数（与服务端 `max_points` 参数一致）
const MAX_POINTS: i64 = 480;

/// 档位与采样间隔的副标题表达式（总览与本页共用）
pub(super) const TIER_STEP_SUBTITLE: &str = "${(tier === 'minute' ? '分钟级' : tier === 'hour' ? '小时级' : '天级') + ' · 每 ' + (step >= 86400 ? ROUND(step / 86400) + ' 天' : step >= 3600 ? ROUND(step / 3600) + ' 小时' : ROUND(step / 60) + ' 分钟') + ' 一个点'}";

/// 曲线图 ECharts option：只用声明式字面量与嵌套表达式（无函数值）
///
/// - `dataset.source` 绑定响应里的稠密 `points`（含 `ts_ms` 与缩放后的
///   `bytes_in_scaled` / `bytes_out_scaled`）；
/// - y 轴上限读 `axis.max`、刻度单位读 `axis.unit`（服务端按窗口峰值选 IEC 单位），
///   避免大流量时出现一长串裸字节数；序列名带单位，默认 tooltip 也带单位；
/// - 空态时服务端给 `axis.unit = "B"` / `axis.max = 1024`，不会退化成「1 B / 1 B」。
pub(super) fn traffic_option() -> Value {
    json!({
        "animation": false,
        "grid": { "left": 4, "right": 12, "top": 30, "bottom": 4, "containLabel": true },
        "tooltip": { "trigger": "axis" },
        "legend": { "right": 0, "top": 0, "itemWidth": 12, "itemHeight": 2, "textStyle": { "fontSize": 12 } },
        "dataset": {
            "source": "${points}",
            "dimensions": ["ts_ms", "bytes_in_scaled", "bytes_out_scaled"]
        },
        "xAxis": {
            "type": "time",
            "axisLabel": { "hideOverlap": true, "fontSize": 11 }
        },
        "yAxis": {
            "type": "value",
            "min": 0,
            "max": "${axis ? axis.max : 1024}",
            "axisLabel": {
                "fontSize": 11,
                "formatter": "${'{value} ' + (axis ? axis.unit : 'B')}"
            }
        },
        "series": [
            {
                "name": "${'入向（' + (axis ? axis.unit : 'B') + '）'}",
                "type": "line",
                "encode": { "x": "ts_ms", "y": "bytes_in_scaled" },
                "showSymbol": false,
                "lineStyle": { "width": 1.5 },
                "areaStyle": { "opacity": 0.12 }
            },
            {
                "name": "${'出向（' + (axis ? axis.unit : 'B') + '）'}",
                "type": "line",
                "encode": { "x": "ts_ms", "y": "bytes_out_scaled" },
                "showSymbol": false,
                "lineStyle": { "width": 1.5 }
            }
        ]
    })
}

/// 曲线下方的合计 / 空态两行（总览与小页共用；`empty_text` 按页面语境给）
pub(super) fn summary_nodes(empty_text: &str) -> Vec<Node> {
    vec![
        // 合计与峰值：曲线只能看形状，具体量级看这一行（原始字节用内置 bytes 过滤器）
        text("${'入向合计 ' + FILTER(totals.bytes_in, 'bytes') + ' · 出向合计 ' + FILTER(totals.bytes_out, 'bytes') + ' · 单桶峰值 ' + FILTER(totals.peak, 'bytes')}")
            .prop("size", "small")
            .prop("color", "secondary")
            .visible_on("${!totals.empty}"),
        text(empty_text)
            .prop("size", "small")
            .prop("color", "secondary")
            .visible_on("${totals.empty}"),
    ]
}

pub fn schema(ctx: &UiCtx) -> Value {
    let card = Node::new("card")
        .prop("title", "流量趋势")
        .prop("subtitle", TIER_STEP_SUBTITLE)
        // 去掉整体外部边框：Budding card 默认 variant 是 outlined（细边框一圈），
        // 这里显式换成 flat（无边框、无阴影，保留 surface 底色）
        .prop("variant", "flat")
        .body(
            [
                toolbar(ctx),
                Node::new("chart")
                    .prop("height", 320)
                    .prop("ariaLabel", "所选时间范围内的入向与出向流量曲线")
                    .prop("option", traffic_option())
                    .test_id("traffic-chart"),
            ]
            .into_iter()
            .chain(summary_nodes(
                "所选范围内没有流量；可能还没有连接过隧道，或时间早于统计保留期",
            )),
        );

    // 页面级 source 与数据默认值：`range` / `tunnelId` 任一变化都会让 source 重取
    Node::new("page")
        .source_with(json!({
            "url": traffic_url(ctx),
            "reloadOn": ["range", "tunnelId"],
        }))
        .data(json!({
            "range": DEFAULT_RANGE_SECS,
            "tunnelId": null,
        }))
        .content("actions", [refresh_button()])
        .body([card])
        .build()
}

/// 页面数据源 URL：起点按当前时间减 `range` 秒计算，隧道为空时不带 `tunnel_id`
fn traffic_url(ctx: &UiCtx) -> String {
    format!(
        "{}?from=${{FLOOR(TIMESTAMP(NOW()) / 1000) - range}}&max_points={MAX_POINTS}${{tunnelId ? '&tunnel_id=' + ENCODEURI(tunnelId) : ''}}",
        ctx.url("/api/stats/traffic")
    )
}

/// 卡片顶部工具条：时间范围预设 + 隧道下拉
fn toolbar(ctx: &UiCtx) -> Node {
    Node::new("flex")
        .prop("gap", 16)
        .prop("align", "center")
        .prop("wrap", true)
        // 去掉 Flex 默认下外边距，避免与图表之间多一截空白
        .prop("noMargin", true)
        .body([range_radio(), tunnel_select(ctx)])
}

/// 时间范围预设：选中值写页面数据域 `range`，由 `reloadOn` 触发重取
fn range_radio() -> Node {
    Node::new("radio")
        .prop("name", "range")
        .prop("label", "时间范围")
        .prop("inline", true)
        .prop("density", "compact")
        .prop("hideDetails", true)
        .prop("defaultValue", DEFAULT_RANGE_SECS)
        .data_items(json!([
            { "label": "1 小时", "value": 3_600 },
            { "label": "6 小时", "value": 21_600 },
            { "label": "24 小时", "value": 86_400 },
            { "label": "7 天", "value": 604_800 },
            { "label": "30 天", "value": 2_592_000 },
            { "label": "90 天", "value": 7_776_000 },
            { "label": "1 年", "value": 31_536_000 },
        ]))
        .on(
            "change",
            json!({ "actions": [
                { "type": "setValue", "props": { "target": "range", "value": "${event.value}" } }
            ]}),
        )
        .test_id("traffic-range")
}

/// 隧道筛选下拉：选项取 `/api/tunnels`，清空 = 全部隧道
fn tunnel_select(ctx: &UiCtx) -> Node {
    Node::new("select")
        .prop("name", "tunnelId")
        .prop("label", "隧道")
        .prop("placeholder", "全部隧道")
        .prop("clearable", true)
        .prop("density", "compact")
        .prop("hideDetails", true)
        .prop("itemTitle", "name")
        .prop("itemValue", "id")
        // 远程选项走节点顶层 source（1.9.7 起不再读 props.items）
        .source(ctx.url("/api/tunnels"))
        .on(
            "change",
            json!({ "actions": [
                { "type": "setValue", "props": { "target": "tunnelId", "value": "${event.value}" } }
            ]}),
        )
        .test_id("traffic-tunnel")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    fn card(schema: &Value) -> &Value {
        &schema["body"][0]
    }

    #[test]
    fn page_switches_range_and_tunnel_and_requests_traffic() {
        let schema = schema();
        assert_eq!(schema["type"], "page");
        assert_eq!(schema["data"]["range"], DEFAULT_RANGE_SECS);
        assert!(schema["data"]["tunnelId"].is_null());

        // 数据源：起点由 NOW() 减 range 得出，隧道为空时不带参数；两个键任一变化都重取
        assert_eq!(schema["source"]["reloadOn"], json!(["range", "tunnelId"]));
        let url = schema["source"]["url"].as_str().unwrap();
        assert!(url.starts_with("/api/stats/traffic?from="), "{url}");
        assert!(url.contains("TIMESTAMP(NOW()) / 1000"), "{url}");
        assert!(url.contains("- range"), "{url}");
        assert!(url.contains("max_points=480"), "{url}");
        assert!(url.contains("tunnel_id="), "{url}");
        assert!(url.contains("ENCODEURI(tunnelId)"), "{url}");

        // 页头刷新按钮
        assert_eq!(
            schema["content"]["actions"][0]["action"]["type"],
            "refreshPage"
        );
        assert_eq!(schema["content"]["actions"][0]["props"]["text"], "刷新");

        // 卡片：标题 + 档位副标题；variant=flat 去掉整体外部边框 / 阴影
        let card = card(&schema);
        assert_eq!(card["type"], "card");
        assert_eq!(card["props"]["title"], "流量趋势");
        assert_eq!(card["props"]["subtitle"], TIER_STEP_SUBTITLE);
        assert_eq!(card["props"]["variant"], "flat");
        assert!(card["props"].get("flat").is_none());
        assert!(TIER_STEP_SUBTITLE.contains("ROUND(step / 60)"));
        assert!(TIER_STEP_SUBTITLE.contains("ROUND(step / 86400)"));
    }

    #[test]
    fn range_radio_writes_page_data_domain() {
        let schema = schema();
        let body = card(&schema)["body"].as_array().unwrap();
        let toolbar = &body[0];
        assert_eq!(toolbar["type"], "flex");
        let radio = &toolbar["body"][0];
        assert_eq!(radio["type"], "radio");
        assert_eq!(radio["props"]["name"], "range");
        assert_eq!(radio["props"]["inline"], true);
        assert_eq!(radio["props"]["defaultValue"], DEFAULT_RANGE_SECS);
        let values: Vec<i64> = radio["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_i64().unwrap())
            .collect();
        assert_eq!(
            values,
            vec![
                3_600, 21_600, 86_400, 604_800, 2_592_000, 7_776_000, 31_536_000
            ]
        );
        let actions = &radio["onEvent"]["change"]["actions"];
        assert_eq!(actions[0]["type"], "setValue");
        assert_eq!(actions[0]["props"]["target"], "range");
        assert_eq!(actions[0]["props"]["value"], "${event.value}");
        assert_eq!(radio["testId"], "traffic-range");
    }

    #[test]
    fn tunnel_select_uses_remote_source_and_writes_page_data_domain() {
        let schema = schema();
        let select = &card(&schema)["body"][0]["body"][1];
        assert_eq!(select["type"], "select");
        assert_eq!(select["props"]["name"], "tunnelId");
        assert_eq!(select["props"]["clearable"], true);
        assert_eq!(select["props"]["itemTitle"], "name");
        assert_eq!(select["props"]["itemValue"], "id");
        // 远程选项走节点顶层 source（不是 props.items）
        assert_eq!(select["source"]["url"], "/api/tunnels");
        assert!(select["props"].get("items").is_none());
        let actions = &select["onEvent"]["change"]["actions"];
        assert_eq!(actions[0]["type"], "setValue");
        assert_eq!(actions[0]["props"]["target"], "tunnelId");
        assert_eq!(actions[0]["props"]["value"], "${event.value}");
        assert_eq!(select["testId"], "traffic-tunnel");
    }

    #[test]
    fn chart_binds_scaled_series_and_axis_unit() {
        let schema = schema();
        let body = card(&schema)["body"].as_array().unwrap();
        let chart = &body[1];
        assert_eq!(chart["type"], "chart");
        assert_eq!(chart["props"]["height"], 320);
        assert_eq!(chart["testId"], "traffic-chart");
        let option = &chart["props"]["option"];
        assert_eq!(option["dataset"]["source"], "${points}");
        assert_eq!(
            option["dataset"]["dimensions"],
            json!(["ts_ms", "bytes_in_scaled", "bytes_out_scaled"])
        );
        // 数据未到时给 B / 1024 兜底，避免 option 表达式在空加载态报错
        assert_eq!(option["yAxis"]["max"], "${axis ? axis.max : 1024}");
        let formatter = option["yAxis"]["axisLabel"]["formatter"].as_str().unwrap();
        assert!(formatter.contains("{value}"), "{formatter}");
        assert!(formatter.contains("axis.unit"), "{formatter}");
        assert_eq!(option["series"][0]["encode"]["y"], "bytes_in_scaled");
        assert_eq!(option["series"][1]["encode"]["y"], "bytes_out_scaled");
        let legend_name = option["series"][0]["name"].as_str().unwrap();
        assert!(legend_name.contains("axis.unit"), "{legend_name}");

        // 合计 / 空态两行仍读原始字节合计；空态文案带「保留期」提示
        let totals = &body[2];
        let empty = &body[3];
        assert!(
            totals["props"]["text"]
                .as_str()
                .unwrap()
                .contains("totals.bytes_in")
        );
        assert_eq!(totals["visibleOn"], "${!totals.empty}");
        assert_eq!(empty["visibleOn"], "${totals.empty}");
        assert!(empty["props"]["text"].as_str().unwrap().contains("保留期"));
    }
}
