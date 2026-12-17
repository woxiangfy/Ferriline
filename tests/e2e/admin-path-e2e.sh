#!/usr/bin/env bash
# 端到端：管理面随机入口路径（E）。
#
# 断言的四件事：
#   1. **没有任何例外**：根路径下的 `/`、`/healthz`、`/readyz`、`/metrics`、`/api/*`、
#      `/favicon.ico`、常见扫描路径全部**直接断连、零字节响应**（不是 404——404 仍等于
#      承认「这里有服务」）；
#   2. 前缀内语义不变：页面可登录、未登录的 `/api/overview` 是 401（不是 404）、
#      带 Bearer 的 `/v1/healthz`、`/v1/readyz`、`/v1/metrics` 是 200、旧的免鉴权
#      `/healthz`、`/readyz`、`/metrics` 已移除（前缀内 404）、前缀内打错路径仍是可读的 JSON 404；
#   3. 会话 Cookie 的 Path 缩到前缀下（同域反代下别的服务拿不到 sid）；
#   4. 前缀稳定：重启不变；删掉 admin.path 才换新的，旧前缀立刻失效（断连）。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18083}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/run-$$"
LOGS="$RUN/logs"
mkdir -p "$LOGS"

PIDS=()
SERVER_PID=""
cleanup() {
  local code=$?
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill "$pid" 2>/dev/null || true
  done
  sleep 0.5
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill -9 "$pid" 2>/dev/null || true
  done
  if [ "$code" -ne 0 ]; then
    echo "---- 失败现场：$RUN（日志见 logs/）----" >&2
    for f in "$LOGS"/*.log; do
      [ -f "$f" ] || continue
      echo "== $(basename "$f")（末 20 行）" >&2
      tail -n 20 "$f" >&2 || true
    done
  fi
  if [ "${KEEP:-0}" = "1" ] || [ "$code" -ne 0 ]; then
    echo "保留临时目录：$RUN" >&2
  else
    rm -rf "$RUN"
  fi
  exit "$code"
}
trap cleanup EXIT

step() { printf '\n[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
ok()   { echo "  ok  - $*"; }
die()  { echo "  FAIL- $*" >&2; exit 1; }
# curl 失败时 -w 会自己输出 000，不要再 `|| echo 000`（会拼成 000000）
hit()  { curl -s  -o /dev/null -w '%{http_code}' --max-time 3 "$1" 2>/dev/null || true; }
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "auto"

[log]
level = "info"
EOF

step "准备"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置口令失败"
# ADR-015：接入方式跟着接入点走；本脚本只测管理面，不动接入点。
[ -f data/admin.path ] || "$FRL" --config frl.toml admin path >/dev/null 2>&1 || true
P=$(cat data/admin.path)
[ -n "$P" ] || die "未生成 admin.path"
[ "${#P}" -ge 8 ] || die "前缀太短: $P"
ok "前缀 $P（${#P} 字符）"
# 探针 /v1/healthz 与指标 /v1/metrics 只认 Bearer 令牌：CLI 现场建一条（明文只打印一次）
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token prefix-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"

start_server() {
  "$FRL" --config frl.toml server >>"$LOGS/server.log" 2>&1 &
  SERVER_PID=$!
  PIDS+=("$SERVER_PID")
  local deadline=$((SECONDS + WAIT_SECS))
  while :; do
    [ "$(v1_hit "$ADMIN_BASE/$P/v1/healthz")" = "200" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
    sleep 0.3
  done
}
start_server
ok "服务端就绪（前缀内 /v1/healthz 带 Bearer 200）"

step "没有任何例外：根路径全部直接断连（零字节响应）"
# curl 在这种情况下拿到空回复：http_code 是 000，响应体为空。
# 判据不能只看 404——404（尤其 JSON 404）依然等于告诉扫描器「这个端口后面有服务」。
for path in "/" "/healthz" "/readyz" "/metrics" "/api/overview" "/favicon.ico" "/.env" "/admin"; do
  code=$(hit "http://127.0.0.1:$PORT_ADMIN$path")
  [ "$code" = "000" ] || die "根路径 $path 期望直接断连（000），实际 $code"
  got=$(body "http://127.0.0.1:$PORT_ADMIN$path")
  [ -z "$got" ] || die "根路径 $path 回了字节（等于承认这里有服务）：$got"
done
ok "8 条根路径全部断连，零字节响应"

step "前缀内：页面与健康检查"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P/")
[ "$code" = "200" ] || die "前缀内 / 期望 200，实际 $code"
html=$(body "http://127.0.0.1:$PORT_ADMIN/$P/")
# 断言外壳已注入前缀：外壳里 `__FRL_BASE__` 占位符注入后是 `var base = "/$P"`；
# `href="/$P/..."` 因为引号后还有内容不会误匹配。
case "$html" in
  *"= \"/$P\""*) : ;;
  *) die "页面没有注入 BASE 前缀（前端会打到根路径上）" ;;
esac
ok "页面 200 且已注入 BASE=/$P"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P")
[ "$code" = "200" ] || die "不带尾斜杠的 /$P 期望 200，实际 $code"
ok "/$P 也 200（不依赖 nest 的边界行为）"
code=$(v1_hit "$ADMIN_BASE/$P/v1/healthz")
[ "$code" = "200" ] || die "前缀内 /v1/healthz 期望 200，实际 $code"
code=$(v1_hit "$ADMIN_BASE/$P/v1/readyz")
[ "$code" = "200" ] || die "前缀内 /v1/readyz 期望 200，实际 $code"
metrics=$(v1_body "$ADMIN_BASE/$P/v1/metrics")
case "$metrics" in *"frl_up 1"*) : ;; *) die "前缀内 /v1/metrics 缺 frl_up" ;; esac
ok "/v1/healthz、/v1/readyz → 200；/v1/metrics 含 frl_up"
for old_path in healthz readyz metrics; do
  code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P/$old_path")
  [ "$code" = "404" ] || die "旧免鉴权 /$old_path 期望已移除（404），实际 $code"
done
ok "旧免鉴权 /healthz、/readyz、/metrics 已移除 → 404"
# /v1/* 只认 Bearer：无令牌、仅 Cookie 都是 401
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P/v1/metrics")
[ "$code" = "401" ] || die "/v1/metrics 无令牌期望 401，实际 $code"
ok "/v1/metrics 无令牌 → 401"
# 前缀内打错路径仍是可读的 JSON 404：走到这儿的人已经知道前缀，不必再藏
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P/api/nope")
[ "$code" = "404" ] || die "前缀内未知路径期望 404，实际 $code"
ok "前缀内未知路径 → 404（前端可读的报错）"

step "前缀内：未登录仍 401（语义不变，不是 404）"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$P/api/overview")
[ "$code" = "401" ] || die "未登录 /api/overview 期望 401，实际 $code"
ok "未登录 → 401"

step "登录：Cookie Path 缩到前缀下"
JAR="$RUN/cookies.txt"
headers=$(curl -s -D - -o /dev/null -c "$JAR" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"e2e-Passw0rd"}' \
  "http://127.0.0.1:$PORT_ADMIN/$P/api/auth/login")
printf '%s' "$headers" | grep -qi "set-cookie:.*Path=/$P/" \
  || die "Cookie 的 Path 不是 /$P/：$(printf '%s' "$headers" | grep -i set-cookie)"
ok "Set-Cookie Path=/$P/"
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 -b "$JAR" \
  "http://127.0.0.1:$PORT_ADMIN/$P/api/overview")
[ "$code" = "200" ] || die "带会话 /api/overview 期望 200，实际 $code"
ok "带会话 → 200"

step "扫描计数：前缀外的请求被计数"
metrics=$(v1_body "$ADMIN_BASE/$P/v1/metrics")
miss=$(printf '%s' "$metrics" | sed -n 's/^frl_admin_miss_total \([0-9]*\).*/\1/p' | head -1)
[ -n "$miss" ] || die "指标里没有 frl_admin_miss_total"
[ "$miss" -ge 8 ] || die "前缀外打了 8 次以上，计数却只有 $miss"
ok "frl_admin_miss_total=$miss（这是「有人在扫」的唯一信号）"

step "CLI 取回前缀：不启动服务、不走 HTTP"
cli=$("$FRL" --config frl.toml admin path)
case "$cli" in *"/$P/"*) : ;; *) die "frl admin path 没打印出当前前缀：$cli" ;; esac
ok "$(printf '%s' "$cli" | head -1)"

step "重启后前缀不变"
kill "$SERVER_PID" 2>/dev/null || true
sleep 1
start_server
[ "$(cat data/admin.path)" = "$P" ] || die "重启后前缀变了"
code=$(v1_hit "$ADMIN_BASE/$P/v1/healthz")
[ "$code" = "200" ] || die "重启后旧前缀失效（$code）"
ok "重启后仍是 /$P"

step "删掉 admin.path：换新前缀，旧前缀立刻失效"
OLD=$P
kill "$SERVER_PID" 2>/dev/null || true
sleep 1
rm -f data/admin.path
NEW=$("$FRL" --config frl.toml admin path | sed -n 's|.*/\([A-Za-z0-9_-]*\)/$|\1|p' | head -1)
[ -n "$NEW" ] || die "重新生成失败"
[ "$NEW" != "$P" ] || die "重新生成的前缀与旧前缀相同"
P="$NEW"
start_server
code=$(v1_hit "$ADMIN_BASE/$P/v1/healthz")
[ "$code" = "200" ] || die "新前缀不可用（$code）"
ok "新前缀 /$P 可用"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/$OLD/v1/healthz")
[ "$code" = "000" ] || die "旧前缀仍可达（$code）：前缀没有真正轮换"
ok "旧前缀 /$OLD 已失效（直接断连）"

step "通过（E：管理面随机入口路径，无例外）"
