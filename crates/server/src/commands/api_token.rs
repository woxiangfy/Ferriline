//! `frl api-token`：对外 API 令牌的创建 / 列表 / 吊销。
//!
//! 直接读写本地 SQLite，不经过 HTTP（与 `frl client` / `frl admin` 同思路）；服务端运行中
//! 也可执行——Bearer 鉴权每次查库，新建/吊销立即生效。明文只在 `create` 输出里出现一次。

use anyhow::{Result, bail};

use crate::api_token;
use crate::cli::ApiTokenAction;
use crate::store::{ApiTokenRow, AuditEntry, Store, now_ms};
use crate::timefmt::format_utc_ms;

pub(crate) async fn api_token_command(store: &Store, action: ApiTokenAction) -> Result<()> {
    match action {
        ApiTokenAction::Create {
            name,
            scope,
            expires_days,
        } => create(store, &name, &scope, expires_days).await,
        ApiTokenAction::List => list(store).await,
        ApiTokenAction::Revoke { target } => revoke(store, &target).await,
    }
}

async fn create(
    store: &Store,
    name: &str,
    scope: &[String],
    expires_days: Option<i64>,
) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        bail!("名称长度需为 1–64 个字符");
    }
    let scopes = api_token::normalize_scopes(scope).map_err(|msg| anyhow::anyhow!(msg))?;
    let now = now_ms();
    let expires_at = match expires_days {
        None => Some(now + api_token::DEFAULT_EXPIRES_DAYS * api_token::DAY_MS),
        Some(0) => None,
        Some(days) if days > 0 => Some(now + days.saturating_mul(api_token::DAY_MS)),
        Some(_) => bail!("--expires-days 不能为负数（0 = 长期有效）"),
    };

    let token = api_token::generate_token();
    let hash = api_token::hash_token(&token);
    let scopes_json = serde_json::to_string(&scopes)?;
    let id = store
        .create_api_token(name, &hash, &scopes_json, "cli", expires_at)
        .await?;
    let detail = format!(
        "name={name} scopes=[{}] expires_at={}",
        scopes.join(","),
        expires_at
            .map(|at| at.to_string())
            .unwrap_or_else(|| "never".to_string())
    );
    record_audit(store, now, "api_token.create", id, name, detail).await;

    println!("API 令牌已创建：{name}（#{id}）");
    println!("  scope：{}", scopes.join(", "));
    println!(
        "  有效期：{}",
        expires_at
            .map(format_utc_ms)
            .unwrap_or_else(|| "长期有效".to_string())
    );
    println!("  令牌（只显示这一次，请立即保存）：");
    println!("{token}");
    if expires_at.is_none() {
        eprintln!(
            "提示：长期有效令牌等同管理员凭据（受 scope 约束），泄露后只能手动吊销，建议改为定期更换"
        );
    }
    Ok(())
}

async fn list(store: &Store) -> Result<()> {
    let rows = store.api_tokens().await?;
    if rows.is_empty() {
        println!("暂无 API 令牌");
        return Ok(());
    }
    let now = now_ms();
    println!(
        "{:<4} {:<20} {:<30} {:<8} {:<20} {:<20} 创建者",
        "ID", "名称", "Scope", "状态", "到期", "最近使用"
    );
    for row in &rows {
        print_row(row, now);
    }
    Ok(())
}

fn print_row(row: &ApiTokenRow, now: i64) {
    let scopes: Vec<&str> = api_token::scopes_from_json(&row.scopes)
        .into_iter()
        .map(|scope| scope.as_str())
        .collect();
    println!(
        "{:<4} {:<20} {:<30} {:<8} {:<20} {:<20} {}",
        row.id,
        row.name,
        scopes.join(","),
        row.status(now),
        row.expires_at
            .map(format_utc_ms)
            .unwrap_or_else(|| "长期".to_string()),
        row.last_used_at
            .map(format_utc_ms)
            .unwrap_or_else(|| "从未".to_string()),
        row.created_by,
    );
}

async fn revoke(store: &Store, target: &str) -> Result<()> {
    let target = target.trim();
    let row = match target.parse::<i64>() {
        Ok(id) => store.api_token_by_id(id).await?,
        Err(_) => store.api_token_by_name(target).await?,
    };
    let Some(row) = row else {
        bail!("令牌不存在: {target}");
    };
    let now = now_ms();
    let changed = store.revoke_api_token(row.id, now).await?;
    if changed {
        record_audit(
            store,
            now,
            "api_token.revoke",
            row.id,
            &row.name,
            format!("name={}", row.name),
        )
        .await;
    }
    println!(
        "已吊销 API 令牌：{}（#{}）{}",
        row.name,
        row.id,
        if changed { "" } else { "（此前已吊销）" }
    );
    Ok(())
}

async fn record_audit(store: &Store, at: i64, action: &str, id: i64, _name: &str, detail: String) {
    let entry = AuditEntry {
        at,
        actor: "cli".to_string(),
        action: action.to_string(),
        target: Some(format!("api_token:{id}")),
        detail: Some(detail),
        ip: None,
    };
    if let Err(err) = store.insert_audit(&entry).await {
        eprintln!("警告：写审计失败（{action}）：{err}");
    }
}
