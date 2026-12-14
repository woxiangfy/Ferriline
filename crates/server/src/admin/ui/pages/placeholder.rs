//! 未迁移页面的占位 Schema。
//!
//! 双轨期（P0–P2）用：菜单完整可见，点进来先看到「本页仍在经典界面」，并给一键跳转。
//! 逐页迁移时只改 `routes::PAGES` 里的 `migrated` 与 `handlers::page_schema` 的分支，
//! 菜单与占位逻辑都不用动。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::{Node, text};
use super::super::routes;

pub fn schema(ctx: &UiCtx, key: &str) -> Option<Value> {
    let meta = routes::page(key)?;
    let target = ctx.url(&format!("/legacy#/{}", meta.key));
    Some(
        // 顶栏已显示路由标题与副标题，内容区不重复
        Node::new("page")
            .body([Node::new("card")
                .prop("title", "本页仍在经典界面")
                .body([
                    text("这一页还没有迁到 Schema 驱动界面。数据与操作都还在经典界面里，功能不受影响。")
                        ,
                    text("迁移进度见 docs/implementation-plan/16-ui-sdui.md §9。")
                        .prop("size", "small"),
                ])
                .content(
                    "actions",
                    [Node::new("button")
                        .prop("text", "打开经典界面")
                        .prop("color", "primary")
                        .prop("variant", "flat")
                        .on(
                            "click",
                            // 宿主动作整页跳转：内核 `navigate` 会把同源相对地址当内部路由，
                            // `/legacy#/clients` 会被拼成 `#/legacy#/clients`（浏览器实测）
                            json!([{
                                "type": "custom",
                                "props": { "name": "frl:goto", "args": { "url": target } }
                            }]),
                        )
                        .test_id("go-legacy")],
                )])
            .test_id("page-placeholder")
            .build(),
    )
}
