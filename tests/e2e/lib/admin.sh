#!/usr/bin/env bash
# 管理面 REST 小工具（e2e 共用）。
#
# CLI 不再提供 client add / tunnel add：登记与建隧道只走管理面（策略闸门与审计都在那里）。
# 这里把「登录 + CSRF + 建客户端 + 建隧道」收敛成一份，避免五个脚本各抄一遍登录流程。
#
# 调用方需先定义 PORT_ADMIN、RUN（临时目录），并在 source 后调用 admin_login。
# 可选：ADMIN_PASSWORD（默认 e2e-Passw0rd）。

ADMIN_PASSWORD=${ADMIN_PASSWORD:-e2e-Passw0rd}
ADMIN_BASE="http://127.0.0.1:$PORT_ADMIN"
JAR="$RUN/cookies.txt"
CSRF=""

# 对外接口 /v1/* 只认 Bearer API 令牌（与 Web Cookie 会话完全独立；旧的免鉴权
# /healthz、/readyz、/metrics 已移除）。令牌用本机 CLI 现场创建、明文只输出一次；
# 探测/抓取所需 scope 严格独立、不隐含：探活要 health:read，指标要 metrics:read。
create_api_token() {
  local name=$1; shift
  local args=(--config frl.toml api-token create --name "$name")
  local scope
  for scope in "$@"; do args+=(--scope "$scope"); done
  "$FRL" "${args[@]}" 2>/dev/null | tail -n 1
}
# 带 Bearer 的 v1 请求（调用方先设 API_TOKEN）
v1_hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 3 -H "Authorization: Bearer $API_TOKEN" "$1" 2>/dev/null || true; }
v1_body() { curl -s --max-time 3 -H "Authorization: Bearer $API_TOKEN" "$1" 2>/dev/null || true; }

# 登录并取 CSRF；失败返回非零（调用方决定提示文案）
admin_login() {
  local login
  login=$(curl -s -c "$JAR" -H 'Content-Type: application/json' \
    -d "{\"username\":\"admin\",\"password\":\"$ADMIN_PASSWORD\"}" \
    "$ADMIN_BASE/api/auth/login")
  CSRF=$(printf '%s' "$login" | sed -n 's/.*"csrf":"\([^"]*\)".*/\1/p')
  if [ -z "$CSRF" ]; then
    echo "管理面登录失败（先确认已在启动服务端前执行 frl admin set-password）：$login" >&2
    return 1
  fi
}

# 带会话 + CSRF 的管理面调用：api METHOD PATH [JSON]
api() {
  local method=$1 path=$2 data=${3:-}
  if [ -n "$data" ]; then
    curl -s -b "$JAR" -c "$JAR" -X "$method" \
      -H 'Content-Type: application/json' -H "X-CSRF-Token: $CSRF" \
      -d "$data" "$ADMIN_BASE$path"
  else
    curl -s -b "$JAR" -c "$JAR" -X "$method" -H "X-CSRF-Token: $CSRF" \
      "$ADMIN_BASE$path"
  fi
}

# 从接入码里取字段：invite_field <t|p|pin> <frl1://...>
# 纯 base64 + sed，不依赖 python（CI 上 `python` 是否存在不可依赖）
invite_field() {
  local field=$1 body=$2 json
  body=${body#frl1://}
  # urlsafe base64 → 标准 base64，并按长度补齐 `=`
  body=$(printf '%s' "$body" | tr '_-' '/+')
  case $((${#body} % 4)) in
    2) body="${body}==" ;;
    3) body="${body}=" ;;
  esac
  if ! json=$(printf '%s' "$body" | base64 -d 2>/dev/null); then
    echo "接入码不是合法的 base64url" >&2
    return 1
  fi
  printf '%s' "$json" | sed -n "s/.*\"$field\":\"\\([^\"]*\\)\".*/\\1/p"
}

# 建客户端并输出接入码（管理面是唯一发码入口）
create_client() {
  local name=$1 out invite
  out=$(api POST /api/clients "{\"name\":\"$name\"}")
  invite=$(printf '%s' "$out" | sed -n 's/.*"invite":"\([^"]*\)".*/\1/p')
  if [ -z "$invite" ]; then
    echo "建客户端 $name 失败：$out" >&2
    return 1
  fi
  printf '%s' "$invite"
}

# 等客户端把服务端下发的隧道表落到本地（客户端日志「本地隧道表已更新 tunnels=N」）
#
# 服务端指标里的「在线」只代表会话已注册，配置同步是随后的异步步骤。不等这一行，
# 紧跟其后的 bench / udp-bench 有概率撞上客户端侧「未知隧道（配置可能尚未同步）」，
# 表现为公网连接被立刻断开（Broken pipe），CI 上偶发、本地很难复现。
# 取日志里**最后一条**更新记录的条数，要求 ≥ 期望值（不要求精确相等，避免多一条少一条就误报）。
# 用法：wait_client_tunnels <client.log> [最少条数]
wait_client_tunnels() {
  local log=$1 min=${2:-1} deadline=$((SECONDS + ${WAIT_SECS:-30})) n
  until n=$(grep -o '本地隧道表已更新 tunnels=[0-9]*' "$log" 2>/dev/null \
      | tail -n 1 | grep -o '[0-9]*$') && [ -n "$n" ] && [ "$n" -ge "$min" ]; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "客户端未在 ${WAIT_SECS:-30}s 内应用隧道表（期望 ≥${min} 条）：$(tail -n 20 "$log" 2>/dev/null)" >&2
      return 1
    fi
    sleep 0.1
  done
}

# 建隧道：create_tunnel <client> <name> <kind> <host:port> [public_port] [extra_json]
# extra_json 是逗号分隔的 `"key":value` 片段（如 '"sni_host":"a.example.com"'）
create_tunnel() {
  local client=$1 name=$2 kind=$3 target=$4 port=${5:-} extra=${6:-}
  local host=${target%:*} tport=${target##*:} body
  body="{\"client_name\":\"$client\",\"name\":\"$name\",\"kind\":\"$kind\""
  body="$body,\"target_host\":\"$host\",\"target_port\":$tport"
  if [ -n "$port" ]; then
    body="$body,\"public_port\":$port"
  fi
  if [ -n "$extra" ]; then
    body="$body,$extra"
  fi
  api POST /api/tunnels "$body}"
}
