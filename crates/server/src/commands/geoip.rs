//! `frl geoip`：数据面国家黑白名单的本地库（加载、校验与状态）。
//!
//! 服务端进程内自己按 mtime 热重载；这里的 `reload` 是**本地校验**入口，
//! 用来在改完文件后确认格式正确，并在库里留一条审计（CLI 与服务端不是同一进程）。

use anyhow::Result;

use crate::cli::GeoipAction;
use crate::config::Config;
use crate::geo::GeoStore;
use crate::store::{AuditEntry, Store, now_ms};

pub(crate) async fn geoip_command(
    config: &Config,
    store: &Store,
    action: GeoipAction,
) -> Result<()> {
    let dir = config.geoip_dir();
    match action {
        GeoipAction::Status => {
            // 状态查询不因库缺失/损坏而失败：运维要看得见「哪里不对」
            match GeoStore::new(dir.clone()).load() {
                Ok(status) => print_status(&dir, &status),
                Err(err) => print_status_missing(&dir, &format!("{err:#}")),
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
            print_status(&dir, &status);
            println!("库文件格式校验通过（服务端会按文件变化自动热重载）");
            Ok(())
        }
    }
}

fn print_status(dir: &std::path::Path, status: &crate::geo::GeoStatus) {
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
    if status.stale {
        println!("  提示      库文件已超过 90 天，建议更新（不阻断）");
    }
    if let Some(err) = &status.last_error {
        println!("  最近错误  {err}");
    }
}

fn print_status_missing(dir: &std::path::Path, error: &str) {
    println!("GeoIP 目录  {}", dir.display());
    println!("  文件      {}", files(dir));
    println!("  状态      未加载");
    println!("  原因      {error}");
    println!(
        "  处理      把 DB-IP Lite Country CSV 放到该目录，命名为 country-v4.csv(.gz) / country-v6.csv(.gz)"
    );
}

/// `built_at` 是秒，`format_ms` 要毫秒
fn format_built_at(secs: i64) -> String {
    crate::timefmt::format_ms(secs.saturating_mul(1000))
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
