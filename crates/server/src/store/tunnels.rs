//! 隧道仓储：CRUD、状态回写与端口占用。

use sqlx::SqliteConnection;

use super::*;

/// 新建隧道的完整定义（`add_tunnel` 是它的简化外壳）
pub struct TunnelSpec<'a> {
    pub client_id: i64,
    pub name: &'a str,
    pub kind: &'a str,
    pub public_port: u16,
    pub sni_host: &'a str,
    pub target_host: &'a str,
    pub target_port: u16,
    pub allow_cidrs: &'a str,
    pub deny_cidrs: &'a str,
    pub allow_countries: &'a str,
    pub deny_countries: &'a str,
    pub rate_kbps: i64,
    /// 隧道级并发连接上限（0 = 不限；UDP 隧道只能是 0）
    pub max_conns: i64,
    /// `none` / `v1` / `v2`（仅 tcp、sni 有效）
    pub proxy_proto: &'a str,
    /// 拒绝连接入表三态：-1 跟随全局 / 0 强制不记 / 1 强制记录
    pub log_denied: i64,
    /// 域名隧道协议：tls / http / both；`None` 表示按默认（sni 新建 = both，
    /// 其余 = tls）
    pub protocol: Option<&'a str>,
}

/// 隧道并发连接上限的取值上界
///
/// 与 `max_conns_per_ip` 同一个量级：单条隧道不可能需要十万级并发，上限的存在是
/// 为了拦住手抖多打一个 0（那会让「限流」变成事实上的「不限」）。
pub const MAX_TUNNEL_CONNS: i64 = 65_535;

/// 归一化并校验隧道级并发上限
fn check_max_conns(kind: &str, value: i64) -> Result<i64> {
    if !(0..=MAX_TUNNEL_CONNS).contains(&value) {
        return Err(invalid(&format!(
            "max_conns 必须在 0..={MAX_TUNNEL_CONNS}（0 表示不限），收到 {value}"
        )));
    }
    // 静默接受一个不会生效的配置是最坏的一种「成功」：UDP 的容量单位是会话，
    // 由 max_udp_sessions_per_tunnel 控制，这里直接拒绝并指路（与 rate_kbps 同口径）
    if kind == "udp" && value > 0 {
        return Err(invalid(
            "UDP 隧道不支持 max_conns，请改用设置项 max_udp_sessions_per_tunnel",
        ));
    }
    Ok(value)
}

/// 拒绝入表三态的取值上界/下界（与迁移里的注释一致）
const LOG_DENIED_RANGE: std::ops::RangeInclusive<i64> = -1..=1;

/// 归一化并校验拒绝入表三态
///
/// 校验落在 store 而不是只做在 REST 层：CLI 与快照导入都绕不过 store，
/// 「HTTP 拒绝、库里却有 -7」是这套代码里反复踩过的坑（与 `check_max_conns` 同口径）。
fn check_log_denied(value: i64) -> Result<i64> {
    if !LOG_DENIED_RANGE.contains(&value) {
        return Err(invalid(&format!(
            "log_denied 必须是 -1（跟随全局）/ 0（强制不记）/ 1（强制记录），收到 {value}"
        )));
    }
    Ok(value)
}

/// 归一化并校验域名隧道协议
///
/// 值域 tls / http / both；只有 `sni`（域名）隧道能选 http / both，其它类型传非 tls
/// 一律拒绝而不是静默忽略（校验在 store，CLI 与快照导入都绕不过）。
fn check_protocol(kind: &str, value: &str) -> Result<&'static str> {
    let value = value.trim();
    let protocol = match value {
        "tls" => "tls",
        "http" => "http",
        "both" => "both",
        _ => {
            return Err(invalid(&format!(
                "protocol 非法: {value}（可选 tls / http / both）"
            )));
        }
    };
    if kind != "sni" && protocol != "tls" {
        return Err(invalid(&format!(
            "只有域名隧道（sni）能设置 protocol={protocol}，非 sni 固定为 tls"
        )));
    }
    Ok(protocol)
}

/// 新建时的协议口径（默认值双轨）：sni 未传填 both（拍板 D2），其余恒 tls
fn protocol_for_create(kind: &str, value: Option<&str>) -> Result<&'static str> {
    match (kind, value) {
        ("sni", None) => Ok("both"),
        (_, None) => Ok("tls"),
        (kind, Some(value)) => check_protocol(kind, value),
    }
}

/// 隧道更新请求：只改传入的字段，`None` 表示不变
///
/// 字段各有各的校验（端口/名称冲突、来源策略与限速、PROXY 模式等），由
/// [`Store::patch_tunnel`] 在同一个事务内整体校验并单条 UPDATE 写入。
///
/// 只改少量字段的调用点（测试、专用写入口）用 `..Default::default()`；完整映射
/// 请求的 PATCH 入口保留全字段字面量，新增字段时靠编译错误提醒接上解析与下发。
#[derive(Debug, Default, Clone, Copy)]
pub struct TunnelPatch<'a> {
    pub name: Option<&'a str>,
    pub public_port: Option<u16>,
    pub target_host: Option<&'a str>,
    pub target_port: Option<u16>,
    pub enabled: Option<bool>,
    pub allow_cidrs: Option<&'a str>,
    pub deny_cidrs: Option<&'a str>,
    pub allow_countries: Option<&'a str>,
    pub deny_countries: Option<&'a str>,
    pub rate_kbps: Option<i64>,
    /// 隧道级并发连接上限；`Some(0)` 表示改回不限
    pub max_conns: Option<i64>,
    /// 拒绝连接入表三态；`None` 表示不变
    pub log_denied: Option<i64>,
    pub proxy_proto: Option<&'a str>,
    /// 域名隧道协议；`None` 表示不变（D5-B：PATCH 可改，不重建监听）
    pub protocol: Option<&'a str>,
}

/// 主机名校验：RFC 1123 风格（字母数字与 `-`，段间 `.`），拒绝通配符与端口
///
/// 不做「尽力猜测」是有意的：`*.example.com`、`a.example.com:443` 这类写法在路由
/// 表里按精确匹配查，永远匹配不到——建成功了却是一条静默不工作的隧道（复审 R8）。
fn is_hostname(host: &str) -> bool {
    frl_proto::http::is_hostname(host)
}

/// 参数非法（管理面映射为 422）
fn invalid(message: &str) -> anyhow::Error {
    anyhow::Error::new(TunnelInvalid(message.to_string()))
}

/// 合并「只改传入字段」后的来源策略与限速
struct NetPolicy {
    allow_cidrs: String,
    deny_cidrs: String,
    allow_countries: String,
    deny_countries: String,
    rate_kbps: i64,
}

/// 按「未传的字段沿用当前值」合并出最终策略并校验（纯函数，不写库）
///
/// `patch_tunnel` 在事务内对每条 PATCH 都调用它合并并校验：规则只此一处，
/// 不会出现「预检一套、写库一套」的漂移。
fn merge_net_policy(
    current: &TunnelRow,
    allow_cidrs: Option<&str>,
    deny_cidrs: Option<&str>,
    allow_countries: Option<&str>,
    deny_countries: Option<&str>,
    rate_kbps: Option<i64>,
) -> Result<NetPolicy> {
    let allow = allow_cidrs
        .unwrap_or(&current.allow_cidrs)
        .trim()
        .to_string();
    let deny = deny_cidrs.unwrap_or(&current.deny_cidrs).trim().to_string();
    crate::acl::Acl::parse(&allow, &deny).map_err(|err| invalid(&err.to_string()))?;
    let allow_countries =
        crate::geo::normalize_list(allow_countries.unwrap_or(&current.allow_countries))
            .map_err(|err| invalid(&err.to_string()))?;
    let deny_countries =
        crate::geo::normalize_list(deny_countries.unwrap_or(&current.deny_countries))
            .map_err(|err| invalid(&err.to_string()))?;
    let rate = rate_kbps.unwrap_or(current.rate_kbps).max(0);
    if current.kind == "udp" && rate > 0 {
        return Err(invalid("UDP 隧道暂不支持限速（rate_kbps），请设为 0"));
    }
    Ok(NetPolicy {
        allow_cidrs: allow,
        deny_cidrs: deny,
        allow_countries,
        deny_countries,
        rate_kbps: rate,
    })
}

/// 公网端口冲突判定（连接版）：新增/改端口与配置导入共用同一套规则
///
/// 按四层协议区分：tcp 与 udp 可共用端口；tcp 与 sni 互斥；两条 sni 只有同主机名
/// 才冲突。在调用方连接/事务上执行，配置导入时才能看见本次事务前面已写入的隧道。
/// `exclude` 是改端口/upsert 时排除自身；`kind` / `sni_host` 取改完之后的值。
pub(super) async fn port_conflict_on(
    conn: &mut SqliteConnection,
    kind: &str,
    public_port: u16,
    sni_host: &str,
    exclude: Option<i64>,
) -> Result<Option<(String, String, String)>> {
    // 没有可排除的行时用一个不存在的 id：隧道 id 从 1 开始
    let exclude = exclude.unwrap_or(-1);
    let port = public_port as i64;
    let row = match kind {
        "udp" => {
            sqlx::query_as(
                "SELECT t.kind, t.name, c.name
                   FROM tunnels t JOIN clients c ON c.id = t.client_id
                  WHERE t.public_port = ? AND t.kind = 'udp' AND t.id <> ? LIMIT 1",
            )
            .bind(port)
            .bind(exclude)
            .fetch_optional(&mut *conn)
            .await?
        }
        "sni" => {
            sqlx::query_as(
                "SELECT t.kind, t.name, c.name
                   FROM tunnels t JOIN clients c ON c.id = t.client_id
                  WHERE t.public_port = ? AND t.id <> ?
                    AND (t.kind = 'tcp' OR (t.kind = 'sni' AND lower(t.sni_host) = ?))
                  LIMIT 1",
            )
            .bind(port)
            .bind(exclude)
            .bind(sni_host)
            .fetch_optional(&mut *conn)
            .await?
        }
        _ => {
            sqlx::query_as(
                "SELECT t.kind, t.name, c.name
                   FROM tunnels t JOIN clients c ON c.id = t.client_id
                  WHERE t.public_port = ? AND t.id <> ? AND t.kind IN ('tcp','sni') LIMIT 1",
            )
            .bind(port)
            .bind(exclude)
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    Ok(row)
}

/// 按 id 查隧道（连接版）：`patch_tunnel` 在事务内读取，保证读到的是将要写的那一行
async fn tunnel_by_id_on(conn: &mut SqliteConnection, id: i64) -> Result<Option<TunnelRow>> {
    let row = sqlx::query_as::<_, TunnelRow>(
        "SELECT id, client_id, name, kind, public_port, sni_host, protocol, target_host,
                target_port, enabled, state, last_error, created_at, allow_cidrs, deny_cidrs,
                allow_countries, deny_countries, rate_kbps, max_conns, log_denied, proxy_proto
         FROM tunnels WHERE id = ? LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row)
}

/// 校验 PROXY 注入模式（连接版）：值域、UDP 限制与「同一目标只能有一种模式」
///
/// 目标按**改完之后**的值判；查询与写入在同一个事务连接上，不受并发修改影响。
async fn check_proxy_proto_on(
    conn: &mut SqliteConnection,
    id: i64,
    client_id: i64,
    kind: &str,
    target_host: &str,
    target_port: i64,
    mode: &str,
) -> Result<&'static str> {
    let mode = frl_proto::stream::ProxyMode::parse(mode)
        .ok_or_else(|| invalid(&format!("proxy_proto 非法: {mode}（可选 none / v1 / v2）")))?;
    if kind == "udp" && mode != frl_proto::stream::ProxyMode::None {
        return Err(invalid(
            "UDP 隧道不支持 PROXY protocol（proxy_proto 只能是 none）",
        ));
    }
    let mode = mode.as_str();
    if let Some((other, other_mode)) = sqlx::query_as::<_, (String, String)>(
        "SELECT name, proxy_proto FROM tunnels
          WHERE client_id = ? AND target_host = ? AND target_port = ? AND id <> ?
            AND lower(proxy_proto) <> ?
          LIMIT 1",
    )
    .bind(client_id)
    .bind(target_host)
    .bind(target_port)
    .bind(id)
    .bind(mode)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Err(invalid(&format!(
            "目标 {}:{} 已被隧道 {other} 使用（proxy_proto={other_mode}），\
             同一目标不能混用 PROXY 模式",
            target_host, target_port
        )));
    }
    Ok(mode)
}

/// PATCH 合并、校验后的整行最终值（单条 UPDATE 一次写入）
struct ResolvedTunnel {
    name: String,
    public_port: i64,
    target_host: String,
    target_port: i64,
    enabled: i64,
    allow_cidrs: String,
    deny_cidrs: String,
    allow_countries: String,
    deny_countries: String,
    rate_kbps: i64,
    max_conns: i64,
    log_denied: i64,
    proxy_proto: String,
    protocol: String,
}

/// 在事务连接上把 PATCH 合并到当前行并完成全部校验（不写库）
///
/// 所有查询都走传入的 `conn`：与随后的 UPDATE 处于同一个 `BEGIN IMMEDIATE` 事务，
/// 校验看到的状态就是写入时的状态，避免预检与落库之间被并发修改插入。
async fn resolve_patch_on(
    conn: &mut SqliteConnection,
    current: &TunnelRow,
    patch: TunnelPatch<'_>,
) -> Result<ResolvedTunnel> {
    // 先做不查库的纯参数校验，再查同名/端口冲突（与旧行为同一报错优先级）
    let name = match patch.name {
        Some(name) => {
            let name = name.trim();
            if name.is_empty() {
                return Err(invalid("隧道名称不能为空"));
            }
            Some(name)
        }
        None => None,
    };
    let target_host = match patch.target_host {
        Some(host) => {
            let host = host.trim();
            if host.is_empty() {
                return Err(invalid("目标主机不能为空"));
            }
            Some(host)
        }
        None => None,
    };
    if patch.target_port == Some(0) {
        return Err(invalid("目标端口不能为 0"));
    }

    let name = match name {
        Some(name) => {
            let duplicated: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM tunnels WHERE client_id = ? AND name = ? AND id <> ?",
            )
            .bind(current.client_id)
            .bind(name)
            .bind(current.id)
            .fetch_one(&mut *conn)
            .await?;
            if duplicated > 0 {
                return Err(anyhow::Error::new(TunnelConflict(format!(
                    "该客户端已有同名隧道: {name}"
                ))));
            }
            name.to_string()
        }
        None => current.name.clone(),
    };
    let target_host = target_host
        .map(str::to_string)
        .unwrap_or_else(|| current.target_host.clone());
    let target_port = patch
        .target_port
        .map(i64::from)
        .unwrap_or(current.target_port);
    let public_port = match patch.public_port {
        Some(port) => {
            // 冲突判定（按四层协议区分）见 `port_conflict_on`
            if let Some((kind, tunnel, client)) = port_conflict_on(
                conn,
                &current.kind,
                port,
                &current.sni_host,
                Some(current.id),
            )
            .await?
            {
                return Err(anyhow::Error::new(TunnelConflict(format!(
                    "对外端口 {}:{} 已被隧道 {}（类型 {}，客户端 {}）占用",
                    current.kind, port, tunnel, kind, client
                ))));
            }
            i64::from(port)
        }
        None => current.public_port,
    };

    let policy = merge_net_policy(
        current,
        patch.allow_cidrs,
        patch.deny_cidrs,
        patch.allow_countries,
        patch.deny_countries,
        patch.rate_kbps,
    )?;
    let max_conns = match patch.max_conns {
        Some(value) => check_max_conns(&current.kind, value)?,
        None => current.max_conns,
    };
    let log_denied = match patch.log_denied {
        Some(value) => check_log_denied(value)?,
        None => current.log_denied,
    };
    let protocol = match patch.protocol {
        Some(value) => check_protocol(&current.kind, value)?.to_string(),
        None => current.protocol.clone(),
    };
    let proxy_proto = match patch.proxy_proto {
        Some(mode) => check_proxy_proto_on(
            conn,
            current.id,
            current.client_id,
            &current.kind,
            &target_host,
            target_port,
            mode,
        )
        .await?
        .to_string(),
        None => current.proxy_proto.clone(),
    };

    Ok(ResolvedTunnel {
        name,
        public_port,
        target_host,
        target_port,
        enabled: patch
            .enabled
            .map(|flag| if flag { 1 } else { 0 })
            .unwrap_or(current.enabled),
        allow_cidrs: policy.allow_cidrs,
        deny_cidrs: policy.deny_cidrs,
        allow_countries: policy.allow_countries,
        deny_countries: policy.deny_countries,
        rate_kbps: policy.rate_kbps,
        max_conns,
        log_denied,
        proxy_proto,
        protocol,
    })
}

impl Store {
    pub async fn tunnels(&self) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, sni_host, protocol, target_host,
                    target_port, enabled, state, last_error, created_at, allow_cidrs, deny_cidrs,
                    allow_countries, deny_countries, rate_kbps, max_conns, log_denied, proxy_proto
             FROM tunnels ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 隧道总数与启用数（首页计数用；不必拉全表再 `len()`）
    pub async fn tunnel_counts(&self) -> Result<(i64, i64)> {
        let (total, enabled): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(enabled), 0) FROM tunnels")
                .fetch_one(&self.pool)
                .await?;
        Ok((total, enabled))
    }

    /// 某客户端的隧道
    pub async fn tunnels_for_client(&self, client_id: i64) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, sni_host, protocol, target_host,
                    target_port, enabled, state, last_error, created_at, allow_cidrs, deny_cidrs,
                    allow_countries, deny_countries, rate_kbps, max_conns, log_denied, proxy_proto
             FROM tunnels WHERE client_id = ? ORDER BY id",
        )
        .bind(client_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 某客户端的隧道定义（下发给 客户端的全量快照，含已禁用的条目）
    pub async fn tunnel_defs(&self, client_id: i64) -> Result<Vec<frl_proto::msg::TunnelDef>> {
        Ok(self
            .tunnels_for_client(client_id)
            .await?
            .into_iter()
            .map(|row| frl_proto::msg::TunnelDef {
                id: row.id,
                kind: row.kind,
                target_host: row.target_host,
                target_port: row.target_port as u16,
                enabled: row.enabled != 0,
                proxy_proto: row.proxy_proto,
            })
            .collect())
    }

    /// 公网端口冲突判定（新增与改端口共用同一套规则）
    ///
    /// 按四层协议区分，这是最容易写错的一处：
    /// - tcp 与 udp 可以共用同一个端口号：不同协议，互不影响；
    /// - tcp 与 sni 不能共用：两者都要 bind 同一个 TCP 端口；
    /// - 两条 sni 只有在同一主机名上才冲突，不同域名本来就该共用 443。
    ///
    /// `exclude` 是改端口时排除自身；`kind` / `sni_host` 取该隧道**改完之后**的值。
    /// 规则只在这里写一遍：早先新增与改端口各写一套，改端口漏了「tcp 与 sni 互斥」、
    /// 又把「不同域名的两条 sni 共用端口」误判成冲突，于是「建得出来、改不过去」。
    async fn port_conflict(
        &self,
        kind: &str,
        public_port: u16,
        sni_host: &str,
        exclude: Option<i64>,
    ) -> Result<Option<(String, String, String)>> {
        let mut conn = self.pool.acquire().await?;
        port_conflict_on(&mut conn, kind, public_port, sni_host, exclude).await
    }

    /// 新增隧道的完整定义（`add_tunnel` 是它的简化外壳）
    ///
    /// 参数校验全在这里做（REST 与 CLI 共用同一套）：管理面不再重复一遍，避免两处规则
    /// 漂移成「UI 放过、CLI 拒绝」或反过来。策略相关的判定（单客户端 allowed_kinds、
    /// 隧道数上限）仍留在管理面，因为它们要读安全策略与单客户端覆盖。
    pub async fn add_tunnel_full(&self, spec: TunnelSpec<'_>) -> Result<i64> {
        let name = spec.name.trim();
        if name.is_empty() {
            return Err(invalid("隧道名称不能为空"));
        }
        if !frl_proto::stream::is_tunnel_kind(spec.kind) {
            return Err(invalid(&format!(
                "隧道类型非法: {}（可选 tcp/udp/sni）",
                spec.kind
            )));
        }
        if spec.target_host.trim().is_empty() {
            return Err(invalid("目标主机不能为空"));
        }
        if spec.target_port == 0 {
            return Err(invalid("目标端口不能为 0"));
        }
        if spec.kind == "sni" {
            let host = spec.sni_host.trim();
            if host.is_empty() {
                return Err(invalid("sni 隧道必须指定 sni_host（按它分流）"));
            }
            // 主机名大小写在 SNI 里不敏感：不归一化就会「建时是 A.example.com、
            // 分流时按 a.example.com 查」，或者两条只差大小写的隧道同时存在、
            // 路由表里互相覆盖，其中一条静默失效（复审 R9）。
            if !is_hostname(host) {
                return Err(invalid(&format!(
                    "sni_host 不是合法主机名: {host}（只支持 a-z0-9.- ，不支持通配符与端口）"
                )));
            }
        } else if !spec.sni_host.trim().is_empty() {
            return Err(invalid("只有 sni 隧道能设置 sni_host"));
        }
        // UDP 目前没有可限速的数据面（限速挂在 relay 上，UDP 走的是会话转发）。
        // 静默接受会让人以为「已经限住了」，不如直接拒绝（复审 R3）。
        if spec.kind == "udp" && spec.rate_kbps > 0 {
            return Err(invalid("UDP 隧道暂不支持限速（rate_kbps），请留空或设为 0"));
        }
        // PROXY protocol：只有 TCP 语义，UDP 上写这段头没有意义（复审 R11）
        let proxy_mode =
            frl_proto::stream::ProxyMode::parse(spec.proxy_proto).ok_or_else(|| {
                invalid(&format!(
                    "proxy_proto 非法: {}（可选 none / v1 / v2）",
                    spec.proxy_proto
                ))
            })?;
        if spec.kind == "udp" && proxy_mode != frl_proto::stream::ProxyMode::None {
            return Err(invalid(
                "UDP 隧道不支持 PROXY protocol（proxy_proto 只能是 none）",
            ));
        }
        // 规则写错要在建隧道时就报错，而不是等到第一条连接被莫名拒绝
        crate::acl::Acl::parse(spec.allow_cidrs, spec.deny_cidrs)
            .map_err(|err| invalid(&err.to_string()))?;
        let allow_countries = crate::geo::normalize_list(spec.allow_countries)
            .map_err(|err| invalid(&err.to_string()))?;
        let deny_countries = crate::geo::normalize_list(spec.deny_countries)
            .map_err(|err| invalid(&err.to_string()))?;
        let max_conns = check_max_conns(spec.kind, spec.max_conns)?;
        let log_denied = check_log_denied(spec.log_denied)?;
        let protocol = protocol_for_create(spec.kind, spec.protocol)?;
        let sni_host = spec.sni_host.trim().to_ascii_lowercase();

        // 冲突判定（按四层协议区分）见 `port_conflict`
        let conflict = self
            .port_conflict(spec.kind, spec.public_port, &sni_host, None)
            .await?;
        if let Some((kind, tunnel, client)) = conflict {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "对外端口 {}:{} 已被隧道 {}（类型 {}，客户端 {}）占用",
                spec.kind, spec.public_port, tunnel, kind, client
            ))));
        }
        let duplicated: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tunnels WHERE client_id = ? AND name = ?")
                .bind(spec.client_id)
                .bind(name)
                .fetch_one(&self.pool)
                .await?;
        if duplicated > 0 {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "该客户端已有同名隧道: {name}"
            ))));
        }

        // 同一个内网目标只能有一种 PROXY 注入模式：目标监听要么期望这段头、要么不期望，
        // 两条隧道写成不同模式必然有一条会被目标当成脏数据（400 / 握手失败）。
        let proxy = proxy_mode.as_str();
        if let Some((other, mode)) = sqlx::query_as::<_, (String, String)>(
            "SELECT name, proxy_proto FROM tunnels
              WHERE client_id = ? AND target_host = ? AND target_port = ?
                AND lower(proxy_proto) <> ?
              LIMIT 1",
        )
        .bind(spec.client_id)
        .bind(spec.target_host)
        .bind(spec.target_port as i64)
        .bind(proxy)
        .fetch_optional(&self.pool)
        .await?
        {
            return Err(invalid(&format!(
                "目标 {}:{} 已被隧道 {other} 使用（proxy_proto={mode}），\
                 同一目标不能混用 PROXY 模式",
                spec.target_host, spec.target_port
            )));
        }

        let id = sqlx::query(
            "INSERT INTO tunnels
                (client_id, name, kind, public_port, sni_host, protocol, target_host, target_port,
                 enabled, state, created_at, allow_cidrs, deny_cidrs, allow_countries,
                 deny_countries, rate_kbps, max_conns, log_denied, proxy_proto)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, 'stopped', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(spec.client_id)
        .bind(name)
        .bind(spec.kind)
        .bind(spec.public_port as i64)
        .bind(&sni_host)
        .bind(protocol)
        .bind(spec.target_host)
        .bind(spec.target_port as i64)
        .bind(now_ms())
        .bind(spec.allow_cidrs.trim())
        .bind(spec.deny_cidrs.trim())
        .bind(allow_countries)
        .bind(deny_countries)
        .bind(spec.rate_kbps.max(0))
        .bind(max_conns)
        .bind(log_denied)
        .bind(proxy)
        .execute(&self.pool)
        .await
        .context("新增隧道失败")?
        .last_insert_rowid();
        Ok(id)
    }

    /// 新增隧道（tcp/udp 的简化外壳，**只在测试里用**）
    ///
    /// 冲突（同端口、同客户端同名）必须先显式检查并给出可辨识的错误：
    /// 交给 SQLite 唯一约束报错的话，调用方只能看到一句 SQL 错误，无法提示占用者。
    /// 生产路径一律走 [`Store::add_tunnel_full`]（策略闸门、审计都在管理面）。
    #[cfg(test)]
    pub async fn add_tunnel(
        &self,
        client_id: i64,
        name: &str,
        kind: &str,
        public_port: u16,
        target_host: &str,
        target_port: u16,
    ) -> Result<i64> {
        self.add_tunnel_full(TunnelSpec {
            client_id,
            name,
            kind,
            public_port,
            sni_host: "",
            target_host,
            target_port,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            max_conns: 0,
            // 简化外壳不指定「拒绝入表」：跟随全局开关
            log_denied: -1,
            proxy_proto: "none",
            protocol: None,
        })
        .await
    }

    /// 启用/禁用隧道；返回是否命中
    pub async fn set_tunnel_enabled(
        &self,
        client_id: i64,
        name: &str,
        enabled: bool,
    ) -> Result<bool> {
        let affected =
            sqlx::query("UPDATE tunnels SET enabled = ? WHERE client_id = ? AND name = ?")
                .bind(if enabled { 1 } else { 0 })
                .bind(client_id)
                .bind(name)
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }

    /// 更新隧道运行状态（由隧道 supervisor 写入）
    pub async fn set_tunnel_state(
        &self,
        tunnel_id: i64,
        state: &str,
        last_error: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE tunnels SET state = ?, last_error = ? WHERE id = ?")
            .bind(state)
            .bind(last_error)
            .bind(tunnel_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 按 id 查隧道
    pub async fn tunnel_by_id(&self, id: i64) -> Result<Option<TunnelRow>> {
        let mut conn = self.pool.acquire().await?;
        tunnel_by_id_on(&mut conn, id).await
    }

    /// 管理面 PATCH 的唯一写入口：同一事务内全量校验并单条 UPDATE 写入
    ///
    /// 用 `BEGIN IMMEDIATE` 先拿写锁（同 `schedules::fire_schedule`）：deferred 事务先
    /// 读后写会在并发提交时撞 `SQLITE_BUSY_SNAPSHOT`（busy_timeout 不生效）；先拿写锁
    /// 后等待走 busy_timeout，且读-校验-写全程串行，不会丢更新，也不再需要 CAS 重试。
    ///
    /// 所有字段在事务内合并成最终值后由一条 UPDATE 落库：任一项校验失败都发生在写库
    /// 之前并随事务回滚，不存在「前面字段已落库、后面字段 422」的半更新。
    pub async fn patch_tunnel(&self, id: i64, patch: TunnelPatch<'_>) -> Result<bool> {
        let mut tx = self
            .pool
            .begin_with(sqlx::AssertSqlSafe("BEGIN IMMEDIATE"))
            .await?;
        let Some(current) = tunnel_by_id_on(&mut tx, id).await? else {
            return Ok(false);
        };
        let resolved = resolve_patch_on(&mut tx, &current, patch).await?;
        let affected = sqlx::query(
            "UPDATE tunnels SET
                 name = ?, public_port = ?, target_host = ?, target_port = ?, enabled = ?,
                 allow_cidrs = ?, deny_cidrs = ?, allow_countries = ?, deny_countries = ?,
                 rate_kbps = ?, max_conns = ?, log_denied = ?, proxy_proto = ?, protocol = ?
             WHERE id = ?",
        )
        .bind(&resolved.name)
        .bind(resolved.public_port)
        .bind(&resolved.target_host)
        .bind(resolved.target_port)
        .bind(resolved.enabled)
        .bind(&resolved.allow_cidrs)
        .bind(&resolved.deny_cidrs)
        .bind(&resolved.allow_countries)
        .bind(&resolved.deny_countries)
        .bind(resolved.rate_kbps)
        .bind(resolved.max_conns)
        .bind(resolved.log_denied)
        .bind(&resolved.proxy_proto)
        .bind(&resolved.protocol)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected == 0 {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 删除隧道
    pub async fn delete_tunnel(&self, id: i64) -> Result<bool> {
        let affected = sqlx::query("DELETE FROM tunnels WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 某协议已占用的公网端口（端口分配器跳过它们）
    ///
    /// `tcp` 要连带跳过 `sni`：两者抢同一个 TCP 端口，分配器看不见 sni 就会
    /// 分到一个已被 443 分流占用的端口，然后在 bind 时失败。
    pub async fn used_ports(&self, kind: &str) -> Result<Vec<u16>> {
        let rows = sqlx::query_scalar::<_, i64>(
            "SELECT public_port FROM tunnels
              WHERE kind = ? OR (kind = 'sni' AND ? = 'tcp')
              ORDER BY public_port",
        )
        .bind(kind)
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|port| u16::try_from(port).ok())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::is_hostname;

    /// 复审 R8：写错的 sni_host 会建出一条「永远匹配不到」的隧道，必须在入口拒绝
    #[test]
    fn sni_host_must_be_a_real_hostname() {
        assert!(is_hostname("a.example.com"));
        assert!(
            is_hostname("A.Example.COM"),
            "大小写在写入前归一，校验阶段不拒绝"
        );
        assert!(is_hostname("localhost"));
        assert!(
            !is_hostname("*.example.com"),
            "通配符永不匹配，不能静默接受"
        );
        assert!(!is_hostname("a.example.com:443"));
        assert!(!is_hostname("https://a.example.com"));
        assert!(!is_hostname("bad..example.com"));
        assert!(!is_hostname("-bad.example.com"));
        assert!(!is_hostname(""));
        assert!(!is_hostname(&"a".repeat(254)));
    }
}
