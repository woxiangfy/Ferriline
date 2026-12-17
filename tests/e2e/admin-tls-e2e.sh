#!/usr/bin/env bash
# 端到端：管理面自签 TLS（D）。
#
# 断言的四件事：
#   1. `[admin] tls = true` 时只监听 HTTPS：明文请求打同一端口拿不到任何响应；
#   2. 会话 Cookie 带 `Secure`（TLS 下不加，等于把 sid 暴露在明文回程里）；
#   3. 启动日志打印的 SHA-256 指纹与证书文件一致（自签唯一的信任锚）；
#   4. 默认 `tls = false` 行为不变（明文 /v1/healthz 带 Bearer 仍 200）——回归由 tcp-e2e.sh
#      覆盖，这里只断言「不配置时不生成 admin_tls 目录」。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18082}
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
# curl 失败时 `-w` 自己会输出 000；再 `|| echo 000` 会拼成 000000（这个坑踩过一次）
hit()  { curl -s  -o /dev/null -w '%{http_code}' --max-time 3 "$1" 2>/dev/null || true; }
# 探针 /v1/healthz 只认 Bearer 令牌（与 Cookie 会话完全独立）
hitk() { curl -sk -o /dev/null -w '%{http_code}' --max-time 3 -H "Authorization: Bearer ${API_TOKEN:-}" "$1" 2>/dev/null || true; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"
tls = true

[log]
level = "info"
EOF

step "准备"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置口令失败"
# 探针 /v1/healthz 只认 Bearer 令牌：CLI 现场建一条（明文只打印一次）
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-probe health:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"
# ADR-015：接入方式跟着接入点走；本脚本只测管理面 TLS，不动接入点。
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hitk "https://127.0.0.1:$PORT_ADMIN/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "HTTPS 管理面未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "HTTPS /v1/healthz（Bearer）→ 200"

step "只监听 HTTPS：明文打同一端口必须拿不到响应"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/v1/healthz")
case "$code" in
  000|400|404) : ;;   # TLS 端口收到明文通常直接断开（000）；个别 curl 会给出 400
  *) die "明文请求竟返回 $code：管理面可能同时在监听 HTTP" ;;
esac
ok "明文请求未得到有效响应（$code）"

step "自签指纹可核对"
fingerprint=$(grep -o 'fingerprint=[0-9A-F:]*' "$LOGS/server.log" | head -1 | cut -d= -f2)
[ -n "$fingerprint" ] || die "启动日志没有打印指纹：$(tail -n 5 "$LOGS/server.log")"
ok "日志指纹 ${fingerprint:0:17}…（${#fingerprint} 字符）"
if command -v openssl >/dev/null 2>&1; then
  actual=$(openssl x509 -in data/admin_tls/cert.pem -fingerprint -sha256 -noout 2>/dev/null \
    | sed -n 's/.*Fingerprint=//p')
  [ "$actual" = "$fingerprint" ] || die "指纹与证书不一致：日志 $fingerprint / openssl $actual"
  ok "与 openssl x509 -fingerprint -sha256 一致"
else
  ok "（本机没有 openssl，跳过文件侧比对）"
fi

step "会话 Cookie 带 Secure"
headers=$(curl -sk -D - -o /dev/null -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"e2e-Passw0rd"}' \
  "https://127.0.0.1:$PORT_ADMIN/api/auth/login")
printf '%s' "$headers" | grep -qi 'set-cookie:.*secure' || die "登录响应没有 Secure：$headers"
printf '%s' "$headers" | grep -qi 'set-cookie:.*httponly' || die "登录响应缺 HttpOnly：$headers"
ok "$(printf '%s' "$headers" | grep -i '^set-cookie:' | head -1 | cut -c1-80)…"

step "默认配置不生成管理面证书目录（tls=false 时行为不变）"
mkdir -p plain/data
cat > plain/frl.toml <<EOF
data_dir = "plain/data"

[admin]
bind = "127.0.0.1:$((PORT_ADMIN + 1))"

[log]
level = "warn"
EOF
"$FRL" --config plain/frl.toml config export --out plain/out.json >/dev/null 2>&1 || true
[ ! -d plain/data/admin_tls ] || die "tls=false 却生成了 admin_tls 目录"
ok "未启用 TLS 时不触碰管理面证书"

step "通过（D：管理面自签 TLS）"
