//! `frl geoip`：数据面国家黑白名单的本地库（加载、校验与状态）。
//!
//! 服务端进程内自己按 mtime 热重载；这里的 `reload` 是**本地校验**入口，
//! 用来在改完文件后确认格式正确，并在库里留一条审计（CLI 与服务端不是同一进程）。

use anyhow::Result;

use crate::cli::GeoipAction;
use crate::config::Config;
use crate::geo::GeoStore;
use crate::store::{AuditEntry, Store, now_ms};

/// 名单使用情况：全局两列 + 配了名单的隧道条数
#[derive(Default)]
struct RuleUsage {
    allow: String,
    deny: String,
    tunnels: usize,
}

/// 从库里读生效的全局名单与隧道条数（读不到就按「未配置」展示）
async fn rule_usage(store: &Store) -> RuleUsage {
    let patch: crate::security::Patch = store
        .setting(crate::security::SECURITY_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let tunnels = store
        .tunnels()
        .await
        .map(|rows| {
            rows.iter()
                .filter(|row| !row.allow_countries.is_empty() || !row.deny_countries.is_empty())
                .count()
        })
        .unwrap_or(0);
    RuleUsage {
        allow: patch.allow_countries.unwrap_or_default(),
        deny: patch.deny_countries.unwrap_or_default(),
        tunnels,
    }
}

pub(crate) async fn geoip_command(
    config: &Config,
    store: &Store,
    action: GeoipAction,
) -> Result<()> {
    let dir = config.geoip_dir();
    match action {
        GeoipAction::Status => {
            let usage = rule_usage(store).await;
            // 状态查询不因库缺失/损坏而失败：运维要看得见「哪里不对」
            match GeoStore::new(dir.clone()).load() {
                Ok(status) => print_status(&dir, &status, &usage),
                Err(err) => print_status_missing(&dir, &format!("{err:#}"), &usage),
            }
            Ok(())
        }
        GeoipAction::Reload => {
            let result = GeoStore::new(dir.clone()).load();
            let detail = match &result {
                Ok(status) => format!(
                    "ok v4_rows={} v6_rows={} built_at={}",
                    status.v4_rows,
                    status.v6_rows,
                    status
                        .built_at
                        .map(format_built_at)
                        .unwrap_or_else(|| "-".to_string())
                ),
                Err(err) => format!("失败: {err:#}"),
            };
            store
                .insert_audit(&AuditEntry {
                    at: now_ms(),
                    actor: "cli".to_string(),
                    action: "geoip.reload".to_string(),
                    target: Some(dir.display().to_string()),
                    detail: Some(detail),
                    ip: None,
                })
                .await?;
            let status = result?;
            print_status(&dir, &status, &rule_usage(store).await);
            println!("库文件格式校验通过（服务端会按文件变化自动热重载）");
            Ok(())
        }
    }
}

fn print_status(dir: &std::path::Path, status: &crate::geo::GeoStatus, usage: &RuleUsage) {
    println!("GeoIP 目录  {}", dir.display());
    println!("  文件      {}", files(dir));
    println!(
        "  状态      {}",
        if status.loaded {
            "已加载"
        } else {
            "未加载"
        }
    );
    println!("  行数      v4={} v6={}", status.v4_rows, status.v6_rows);
    println!(
        "  库日期    {}",
        status
            .built_at
            .map(format_built_at)
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "  文件大小  {} 字节{}",
        status.source_bytes,
        if is_compressed(dir) {
            "（压缩后）"
        } else {
            ""
        }
    );
    println!(
        "  全局名单  允许 {}  拒绝 {}",
        if usage.allow.is_empty() {
            "（不限）"
        } else {
            &usage.allow
        },
        if usage.deny.is_empty() {
            "（不限）"
        } else {
            &usage.deny
        }
    );
    println!(
        "  隧道名单  {} 条隧道配置了国家名单（只能比全局更严）",
        usage.tunnels
    );
    // 只有 v4 库 + 任何一侧开了名单 = 所有 IPv6 访客按「未知公网」处理，
    // 在 allow 模式下就是全拒。这是最容易「配完看着没启用」的坑，必须显式说出来。
    if status.loaded
        && status.v6_rows == 0
        && (!usage.allow.is_empty() || !usage.deny.is_empty() || usage.tunnels > 0)
    {
        println!(
            "  警告      库里没有 IPv6 段：IPv6 访客会按「国家未知」判定，允许名单模式下将全部被拒"
        );
    }
    if status.stale {
        println!("  提示      库文件已超过 90 天，建议更新（不阻断）");
    }
    if let Some(err) = &status.last_error {
        println!("  最近错误  {err}");
    }
}

fn print_status_missing(dir: &std::path::Path, error: &str, usage: &RuleUsage) {
    println!("GeoIP 目录  {}", dir.display());
    println!("  文件      {}", files(dir));
    println!("  状态      未加载");
    println!("  原因      {error}");
    if !usage.allow.is_empty() || !usage.deny.is_empty() || usage.tunnels > 0 {
        println!("  警告      已配置国家名单但库不可用：数据面会把未知来源按拒绝处理");
    }
    println!(
        "  处理      把 DB-IP Lite Country CSV 放到该目录，命名为 country-v4.csv(.gz) / country-v6.csv(.gz)"
    );
}

/// `built_at` 是秒，`format_utc_ms` 要毫秒
fn format_built_at(secs: i64) -> String {
    crate::timefmt::format_utc_ms(secs.saturating_mul(1000))
}

fn files(dir: &std::path::Path) -> String {
    let mut parts = Vec::new();
    for base in crate::geo::LIBRARY_FILES {
        match crate::geo::resolve_file(dir, base) {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| base.to_string());
                let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                parts.push(format!("{name}（{size} 字节）"));
            }
            None => parts.push(format!("{base} / {base}.gz（缺失）")),
        }
    }
    parts.join("，")
}

fn is_compressed(dir: &std::path::Path) -> bool {
    crate::geo::LIBRARY_FILES.iter().any(|base| {
        crate::geo::resolve_file(dir, base)
            .and_then(|path| path.extension().map(|ext| ext == "gz"))
            .unwrap_or(false)
    })
}
