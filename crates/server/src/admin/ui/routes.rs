//! 路由表——**菜单的唯一来源**。
//!
//! `$menu`、`$tabs`、`$route` 与 `outlet` 全部由这份表投影（见 Budding「后台与路由」）；
//! 壳不接受第二份菜单配置，改标题 / 图标 / 顺序只改这里。
//!
//! P1 已迁：总览 + 六个只读页（客户端 / 隧道 / 接入点 / 连接日志 / 审计 / 配置快照）。
//! P2 已迁：写操作页（隧道 / 接入点 / 安全策略 / 设置）。
//! 全部页面迁移后 `placeholder` 无人引用；保留它给以后新增页面用，
//! [`super::pages::placeholder`] 会渲染「本页仍在经典界面」并给一键跳转。
//! 逐页迁移只改 `migrated` 与 `pages::schema` 的一个分支，菜单结构本身不用动。

use serde_json::{Value, json};

use super::ctx::UiCtx;

/// 一个页面的静态元信息（顺序、标题、图标、旧页 key）
///
/// 这里同时是「已知页面清单」：`/api/ui/pages/{key}` 用它判 404，
/// 拼错 key 不会静默退化成空页面。
pub struct PageMeta {
    pub key: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
    pub subtitle: &'static str,
    /// 是否已迁到 SDUI（false → 占位页，指向经典界面）
    pub migrated: bool,
}

/// 页面清单，顺序即菜单顺序（与旧页 `PAGES` 一致，避免双轨期两边顺序打架）
pub const PAGES: &[PageMeta] = &[
    PageMeta {
        key: "overview",
        title: "总览",
        icon: "mdi-view-dashboard",
        subtitle: "实时状态与接入点健康度",
        migrated: true,
    },
    PageMeta {
        key: "clients",
        title: "客户端",
        icon: "mdi-account-outline",
        subtitle: "接入身份、凭据与单机策略",
        migrated: true,
    },
    PageMeta {
        key: "tunnels",
        title: "隧道",
        icon: "mdi-lan",
        subtitle: "公网端口、目标与来源限制",
        migrated: true,
    },
    PageMeta {
        key: "endpoints",
        title: "接入点",
        icon: "mdi-cube-outline",
        subtitle: "监听端口与它允许的接入方式",
        migrated: true,
    },
    PageMeta {
        key: "security",
        title: "安全策略",
        icon: "mdi-shield-outline",
        subtitle: "全局容量、限流与封禁阈值",
        migrated: true,
    },
    PageMeta {
        key: "settings",
        title: "设置",
        icon: "mdi-cog",
        subtitle: "公网主机、端口区间与日志保留",
        migrated: true,
    },
    PageMeta {
        key: "snapshots",
        title: "配置快照",
        icon: "mdi-archive-outline",
        subtitle: "变更历史与精确回滚",
        migrated: true,
    },
    PageMeta {
        key: "logs",
        title: "连接日志",
        icon: "mdi-format-list-bulleted",
        subtitle: "最近的转发明细",
        migrated: true,
    },
    PageMeta {
        key: "audit",
        title: "审计",
        icon: "mdi-file-document",
        subtitle: "管理面操作留痕",
        migrated: true,
    },
];

/// 按 key 查页面元信息（未知 key 返回 `None` → 404）
pub fn page(key: &str) -> Option<&'static PageMeta> {
    PAGES.iter().find(|meta| meta.key == key)
}

/// 路由表：菜单 / 页签 / 面包屑 / outlet 的唯一输入
pub fn routes(ctx: &UiCtx) -> Value {
    let items: Vec<Value> = PAGES
        .iter()
        .enumerate()
        .map(|(index, meta)| {
            // 未迁移的页面走占位端点，并把目标页带进 query——占位页据此给「去经典界面」的深链
            let schema = if meta.migrated {
                ctx.url(&format!("/api/ui/pages/{}", meta.key))
            } else {
                ctx.url(&format!("/api/ui/pages/placeholder?page={}", meta.key))
            };
            json!({
                "path": if meta.key == "overview" { "/".to_string() } else { format!("/{}", meta.key) },
                "name": meta.key,
                "title": meta.title,
                "icon": meta.icon,
                "schema": schema,
                "meta": { "order": (index as i64 + 1) * 10, "subtitle": meta.subtitle },
            })
        })
        .collect();

    Value::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_cover_every_page_and_prefix_schema_urls() {
        let ctx = UiCtx::new("/abc");
        let routes = routes(&ctx);
        let list = routes.as_array().expect("路由表是数组");
        assert_eq!(list.len(), PAGES.len());
        for (item, meta) in list.iter().zip(PAGES) {
            let schema = item["schema"].as_str().expect("schema 是字符串");
            assert!(
                schema.starts_with("/abc/api/ui/pages/"),
                "前缀必须注入：{schema}"
            );
            assert_eq!(item["name"], meta.key);
        }
        // 首条必须是总览（affix 定位在菜单顶部）
        assert_eq!(list[0]["path"], "/");
        assert_eq!(list[0]["meta"]["order"], 10);
    }

    #[test]
    fn every_page_is_migrated_and_points_at_its_own_schema() {
        let ctx = UiCtx::new("");
        let routes = routes(&ctx);
        for item in routes.as_array().unwrap() {
            assert!(
                item["schema"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("/api/ui/pages/{}", item["name"].as_str().unwrap())),
                "已迁移页必须指向自己的 schema 端点：{item}"
            );
        }
    }

    #[test]
    fn every_icon_exists_in_bundled_subset() {
        // 内置图标子集只有 83 个字形，写错名字会静默空白——用清单兜住
        let icons = include_str!("../../../../../assets/ui-vendor/1.9.4/budding-icons.json");
        for meta in PAGES {
            let needle = format!("\"{}\"", meta.icon);
            assert!(icons.contains(&needle), "图标不在内置子集里：{}", meta.icon);
        }
    }
}
