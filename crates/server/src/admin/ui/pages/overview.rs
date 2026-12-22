//! 总览页 Schema：四张主指标卡 + 四张次指标卡 + 近 24 小时流量曲线 + 接入点表 + 最近操作表。
//! 数据全部指向现有 REST（`/api/overview`、`/api/stats/traffic`、`/api/audit`），
//! **Schema 里没有一个数字**（16 册硬规则 2）。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::parts::{mono, table};

/// 页面级数据源：5 秒刷新一次
const REFRESH_MS: u64 = 5_000;

pub fn schema(ctx: &UiCtx) -> Value {
    let mut body: Vec<Node> = Vec::new();

    // 有「已启用但没在监听」的隧道时先报警：这一条比任何指标都值得先看
    // （用一条 alert 而不是把卡片边框标红，说明能写全）
    body.push(
        Node::new("alert")
            .prop("type", "warning")
            .prop("variant", "tonal")
            .prop("title", "有已启用但未监听的隧道")
            .prop(
                "text",
                "${tunnels_enabled - tunnels_running} 条隧道处于启用状态但没有在监听端口，客户端接入后会连不上。点「隧道」页看具体是哪几条。",
            )
            .visible_on("${tunnels_enabled > tunnels_running}")
            .test_id("overview-tunnel-warning"),
    );

    // 第一排：要不要现在处理
    body.push(
        Node::new("grid").prop("columns", 4).prop("gap", 12).body([
            stat(
                "在线客户端",
                "${clients_online} / ${clients_total}",
                "${clients_total === 0 ? '还没有登记任何客户端' : (clients_online === 0 ? '全部离线' : clients_online + ' 台已接入')}",
            ),
            stat(
                "在线会话",
                "${sessions_online | number}",
                "${sessions_online ? sessions_online + ' 条链路在复用' : '无活跃会话'}",
            ),
            stat(
                "运行中的隧道",
                "${tunnels_running} / ${tunnels_total}",
                "${tunnels_enabled > tunnels_running ? (tunnels_enabled - tunnels_running) + ' 条已启用但未监听' : (tunnels_enabled === tunnels_total ? '全部已启用并监听' : '启用 ' + tunnels_enabled + ' 条')}",
            ),
            stat(
                "活动连接",
                "${active_streams | number}",
                "正在转发的流",
            ),
        ]),
    );

    // 第二排：系统自身的量
    body.push(Node::new("grid").prop("columns", 4).prop("gap", 12).body([
        stat("入向流量", "${fmtBytes(bytes_in)}", "自本次启动累计"),
        stat("出向流量", "${fmtBytes(bytes_out)}", "自本次启动累计"),
        stat(
            "配置版本",
            "${'#' + FILTER(config_revision, 'number')}",
            "每次变更递增",
        ),
        stat(
            "运行时长",
            "${fmtDuration(uptime_secs)}",
            "自服务端启动算起",
        ),
    ]));

    // 近 24 小时流量：数据走聚合接口，绘图交给 echarts Pack（option 由宿主 helper 生成）。
    // source 挂在卡片上（不是图表上）：接口返回对象 `{tier, step, from, to, points}` 会按
    // 同名键写进卡片数据域，子节点（曲线 / 脚注 / 空态）直接读 `points` 等字段。注意
    // **不是** `items`：只有响应体本身是数组时内核才包成 `{items: [...]}`，对象响应不会。
    body.push(
        Node::new("card")
            .prop("title", "近 24 小时流量")
            .prop("subtitle", "${trafficCaption(from, to, step, tier)}")
            .source_with(json!({
                "url": ctx.url("/api/stats/traffic?max_points=480"),
                "autoRefresh": 60_000,
            }))
            .body([
                Node::new("chart")
                    .prop("height", 200)
                    .prop("ariaLabel", "近 24 小时入向与出向流量曲线")
                    .prop("option", "${trafficOption(points, from, to, step)}")
                    .test_id("overview-traffic"),
                // 合计与峰值：曲线只能看形状，具体量级看这一行
                Node::new("text")
                    .prop("text", "${trafficFoot(points)}")
                    .prop("size", "small")
                    .prop("color", "secondary")
                    .visible_on("${!trafficTotals(points).empty}"),
                Node::new("text")
                    .prop("text", "近 24 小时没有流量；还没有连接过隧道")
                    .prop("size", "small")
                    .prop("color", "secondary")
                    .visible_on("${trafficTotals(points).empty}"),
            ]),
    );

    // 接入点：`/api/overview` 已带 `endpoints`，不再单开一次请求
    body.push(
        Node::new("card")
            .prop("title", "接入点")
            .prop("subtitle", "${endpoints_running + ' / ' + endpoints_total + ' 监听中'}")
            .body([table(
                json!([
                    { "key": "listen", "label": "监听", "width": 180, "body": mono("${record.listen}") },
                    { "key": "methods", "label": "接入方式", "body": mono("${record.methods | join:\" · \"}") },
                    { "key": "running", "label": "状态", "width": 110, "body": Node::new("chip")
                        .prop("text", "${record.running ? '监听中' : '未监听'}")
                        .prop("color", "${record.running ? 'success' : 'warning'}")
                        .prop("variant", "tonal")
                        .prop("size", "small")
                        .build() },
                    { "key": "name", "label": "名称", "body": mono("${record.name}") }
                ]),
                Some("没有启用中的接入点，客户端无处接入"),
            )
            .data_exp_items("${endpoints}")
            .test_id("overview-endpoints")])
            // 卡片动作区在底部
            .content("actions", [more_link("管理接入点", "/endpoints")]),
    );

    // 最近操作：审计接口单独取数（总览不塞进 overview 响应，保持 REST 各自单纯）
    body.push(
        Node::new("card")
            .prop("title", "最近操作")
            .prop("subtitle", "管理面的最后 6 条留痕")
            .body([table(
                json!([
                    { "key": "at", "label": "时间", "width": 130, "body": text("${ago(record.at)}").build() },
                    { "key": "action", "label": "动作", "body": mono("${record.action}") },
                    { "key": "target", "label": "对象", "body": text("${record.target || '-'}").build() },
                    { "key": "actor", "label": "操作者", "body": text("${record.actor || '-'}").build() }
                ]),
                Some("还没有操作记录"),
            )
            .source(ctx.url("/api/audit?limit=6"))
            .test_id("overview-audit")])
            .content("actions", [more_link("全部审计", "/audit")]),
    );

    // 不再写 page 的 `title` / `subtitle`：壳的顶栏已经显示路由标题与副标题，
    // 内容区再重复一遍只是占地方
    Node::new("page")
        .source_with(json!({
            "url": ctx.url("/api/overview"),
            "autoRefresh": REFRESH_MS,
        }))
        .body(body)
        .build()
}

/// 指标卡：标题 + 大号数值 + 说明
fn stat(title: &str, value: &str, desc: &str) -> Node {
    Node::new("card").prop("variant", "tonal").body([
        text(title).prop("size", "small"),
        text(value).style(json!({ "fontSize": "24px", "fontWeight": 600, "lineHeight": 1.25 })),
        text(desc).prop("size", "small"),
    ])
}

/// 卡片底部的「去处理」链接（卡片动作区只能放底部）
fn more_link(label: &str, path: &str) -> Node {
    Node::new("button")
        .prop("text", label)
        .prop("appendIcon", "mdi-chevron-right")
        .prop("variant", "text")
        .prop("size", "small")
        .action(json!({ "type": "navigate", "props": { "path": path } }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        super::schema(&UiCtx::new(""))
    }

    /// 回归：`/api/stats/traffic` 返回的是对象 `{tier, step, from, to, points}`，
    /// `source` 按同名键写进卡片数据域（只有数组响应才会被内核包成 `items`）。
    /// 流量曲线 / 脚注 / 空态必须读 `points`，否则参数恒为 undefined、曲线永远全 0
    /// （2026-12-22 线上首页流量图为 0 的根因）。
    #[test]
    fn traffic_chart_reads_points_from_object_response() {
        let schema = schema();
        let cards = schema["body"].as_array().expect("页面 body");
        let traffic_card = cards
            .iter()
            .find(|card| card["props"]["title"] == "近 24 小时流量")
            .expect("近 24 小时流量卡片");
        assert_eq!(
            traffic_card["source"]["url"],
            "/api/stats/traffic?max_points=480"
        );
        let body = traffic_card["body"].as_array().expect("卡片 body");
        let chart = &body[0];
        assert_eq!(chart["type"], "chart");
        assert_eq!(
            chart["props"]["option"],
            "${trafficOption(points, from, to, step)}"
        );
        let text = body[1]["props"]["text"].as_str().expect("脚注表达式");
        assert_eq!(text, "${trafficFoot(points)}");
        let shown = body[1]["visibleOn"].as_str().expect("脚注显示条件");
        assert_eq!(shown, "${!trafficTotals(points).empty}");
        let empty = body[2]["visibleOn"].as_str().expect("空态显示条件");
        assert_eq!(empty, "${trafficTotals(points).empty}");
        // 这些表达式都不应再出现旧键 `items`
        let card_json = serde_json::to_string(traffic_card).unwrap();
        assert!(!card_json.contains("trafficOption(items"));
        assert!(!card_json.contains("trafficFoot(items)"));
        assert!(!card_json.contains("trafficTotals(items)"));
    }
}
