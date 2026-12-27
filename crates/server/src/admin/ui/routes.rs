//! 路由表——**菜单的唯一来源**。
//!
//! `$menu`、`$tabs`、`$route` 与 `outlet` 全部由这份表投影（见 Budding「后台与路由」）；
//! 壳不接受第二份菜单配置，改标题 / 图标 / 顺序只改这里。

use serde_json::{Value, json};

use super::ctx::UiCtx;

/// 一个页面的静态元信息（顺序、标题、图标、副标题）
///
/// 这里同时是「已知页面清单」：`/api/ui/pages/{key}` 用它判 404，
/// 拼错 key 不会静默退化成空页面。
pub struct PageMeta {
    pub key: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
    pub subtitle: &'static str,
}

/// 页面清单，顺序即菜单顺序
///
/// 顺序约定：总览 / 流量（运行监控）→ 客户端 / 隧道 / 接入点（按接入与转发依赖配置）
/// → 安全策略 / API 令牌（访问与凭据）→ 连接日志 / 审计 / 配置快照（数据面明细 →
/// 管理面留痕 → 配置历史与回滚）→ 设置（低频系统项收尾）。
pub const PAGES: &[PageMeta] = &[
    PageMeta {
        key: "overview",
        title: "总览",
        icon: "mdi-view-dashboard",
        subtitle: "实时状态与接入点健康度",
    },
    PageMeta {
        key: "traffic",
        title: "流量",
        icon: "mdi-pulse",
        subtitle: "历史流量趋势与统计档位",
    },
    PageMeta {
        key: "clients",
        title: "客户端",
        icon: "mdi-account-outline",
        subtitle: "接入身份、凭据与单机策略",
    },
    PageMeta {
        key: "tunnels",
        title: "隧道",
        icon: "mdi-lan",
        subtitle: "公网端口、目标与来源限制",
    },
    PageMeta {
        key: "endpoints",
        title: "接入点",
        icon: "mdi-cube-outline",
        subtitle: "监听端口与它允许的接入方式",
    },
    PageMeta {
        key: "security",
        title: "安全策略",
        icon: "mdi-shield-outline",
        subtitle: "全局容量、限流与封禁阈值",
    },
    PageMeta {
        key: "api_tokens",
        title: "API 令牌",
        icon: "mdi-lock-outline",
        subtitle: "对外接口 Bearer 凭据与权限",
    },
    PageMeta {
        key: "logs",
        title: "连接日志",
        icon: "mdi-format-list-bulleted",
        subtitle: "最近的转发明细",
    },
    PageMeta {
        key: "audit",
        title: "审计",
        icon: "mdi-file-document",
        subtitle: "管理面操作留痕",
    },
    PageMeta {
        key: "snapshots",
        title: "配置快照",
        icon: "mdi-archive-outline",
        subtitle: "变更历史与精确回滚",
    },
    PageMeta {
        key: "settings",
        title: "设置",
        icon: "mdi-cog",
        subtitle: "公网主机、端口区间与日志保留",
    },
];

/// 路由表：菜单 / 页签 / 面包屑 / outlet 的唯一输入
pub fn routes(ctx: &UiCtx) -> Value {
    let items: Vec<Value> = PAGES
        .iter()
        .enumerate()
        .map(|(index, meta)| {
            let schema = ctx.url(&format!("/api/ui/pages/{}", meta.key));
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

    /// 菜单分组顺序：监控 → 按依赖配置的接入与转发资源 → 安全凭据 → 记录类 → 设置收尾
    #[test]
    fn menu_order_follows_monitoring_entities_security_records_settings() {
        let keys: Vec<&str> = PAGES.iter().map(|meta| meta.key).collect();
        assert_eq!(
            keys,
            vec![
                "overview",
                "traffic",
                "clients",
                "tunnels",
                "endpoints",
                "security",
                "api_tokens",
                "logs",
                "audit",
                "snapshots",
                "settings",
            ],
            "菜单顺序变更要同步 routes 单测、ui::tests 页面清单断言与 UI 用例"
        );
    }

    #[test]
    fn every_page_points_at_its_own_schema() {
        let ctx = UiCtx::new("");
        let routes = routes(&ctx);
        for item in routes.as_array().unwrap() {
            assert!(
                item["schema"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("/api/ui/pages/{}", item["name"].as_str().unwrap())),
                "每页必须指向自己的 schema 端点：{item}"
            );
        }
    }

    #[test]
    fn every_icon_exists_in_bundled_subset() {
        // 内置图标子集只有 86 个字形，写错名字或漏掉 `mdi-` 前缀都会静默空白——
        // 按清单里的 `mdi` 字段精确比对，不能只做子串匹配
        let raw = include_str!("../../../../../assets/ui-vendor/budding-icons.json");
        let manifest: Value = serde_json::from_str(raw).expect("图标清单是 JSON");
        let available: Vec<&str> = manifest["icons"]
            .as_array()
            .expect("icons 是数组")
            .iter()
            .filter_map(|item| item["mdi"].as_str())
            .collect();
        for meta in PAGES {
            assert!(
                available.contains(&meta.icon),
                "图标不在内置子集里：{}",
                meta.icon
            );
        }
    }
}
