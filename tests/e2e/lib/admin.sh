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
