#!/usr/bin/env bash
# 端到端冒烟：单承载 + 单隧道 TCP + 4 MiB×4 连接字节校验 + 管理面鉴权边界。
#
# 用法：
#   tests/e2e/tcp-e2e.sh                 # 默认 tls 承载
#   CARRIER=wss tests/e2e/tcp-e2e.sh     # 换承载：tls|tcp|ws|wss|httpupgrade|quic
#   KEEP=1 tests/e2e/tcp-e2e.sh          # 保留现场（临时目录与日志）
#
# 约定（见 AGENTS.md 4.3）：端口固定 18xxx 段，结束自清理，失败留日志并返回非 0。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

CARRIER=${CARRIER:-tls}
BYTES=${BYTES:-4194304}
CONNS=${CONNS:-4}
WAIT_SECS=${WAIT_SECS:-30}

case "$CARRIER" in
  tls)         PORT_CARRIER=${PORT_CARRIER:-18024} ;;
  tcp)         PORT_CARRIER=${PORT_CARRIER:-18025} ;;
  wss)         PORT_CARRIER=${PORT_CARRIER:-18026} ;;
  quic)        PORT_CARRIER=${PORT_CARRIER:-18027} ;;
  httpupgrade) PORT_CARRIER=${PORT_CARRIER:-18028} ;;
  ws)          PORT_CARRIER=${PORT_CARRIER:-18029} ;;
  *) echo "未知承载: $CARRIER" >&2; exit 2 ;;
esac
PORT_ADMIN=${PORT_ADMIN:-18080}
PORT_TUNNEL=${PORT_TUNNEL:-10011}
PORT_ECHO=${PORT_ECHO:-19011}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frl-client.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frl-client"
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
hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$1" || echo 000; }
# 注意：不要用 `curl | grep -q`——pipefail 下 grep 提前退出会让 curl 收到 SIGPIPE（141），
# 使循环永远不成立。这里先取全文再匹配。
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }

cd "$RUN"
# 明文承载（ws / tcp）默认拒绝携带 token（ADR-012），本脚本要单独验它们，因此按需打开
PLAINTEXT_SEC=""
case "$CARRIER" in
  ws|tcp) PLAINTEXT_SEC="allow_plaintext_token = true" ;;
esac
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"

[security]
$PLAINTEXT_SEC

[log]
level = "info"
EOF

step "准备：接入点 127.0.0.1:$PORT_CARRIER（承载 $CARRIER）"
# ADR-015：方式跟着接入点走。ADR-016 起接入码只声明 wss/httpupgrade/quic；裸 tls 与
# 明文 ws/tcp 降为调试方式，本脚本要验它们时额外勾一个 wss，让发码能通过。
case "$CARRIER" in
  wss|httpupgrade|quic) ENDPOINT_METHODS="$CARRIER" ;;
  *) ENDPOINT_METHODS="$CARRIER,wss" ;;
esac
"$FRL" --config frl.toml endpoint methods 1 "$ENDPOINT_METHODS" >"$LOGS/endpoint.log" 2>&1 \
  || die "设置接入方式失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_CARRIER" >>"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败"
"$FRL" --config frl.toml endpoint list >>"$LOGS/endpoint.log" 2>&1 || die "endpoint list 失败"
ok "carrier=$CARRIER access-point=127.0.0.1:$PORT_CARRIER"

step "签发接入码与隧道"
"$FRL" --config frl.toml client add --name e2e-a >"$LOGS/client-add.log" 2>&1 || die "client add 失败"
INVITE=$(grep -o 'frl1://[A-Za-z0-9_=-]*' "$LOGS/client-add.log" | head -1)
[ -n "$INVITE" ] || die "未解析到接入码：$(cat "$LOGS/client-add.log")"
ok "接入码 ${#INVITE} 字符"

# 接入码只含 wss/httpupgrade/quic；调试承载（tls/ws/tcp）用裸 token + --pin/--path。
case "$CARRIER" in
  wss|httpupgrade|quic)
    CLIENT_ARGS=(--token "$INVITE" --server "127.0.0.1:$PORT_CARRIER")
    ;;
  *)
    TOKEN=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
print(json.loads(base64.urlsafe_b64decode(body+'=='))['t'])" "$INVITE")
    PIN=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
print(json.loads(base64.urlsafe_b64decode(body+'=='))['pin'])" "$INVITE")
    BRIDGE_PATH=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
print(json.loads(base64.urlsafe_b64decode(body+'=='))['p'])" "$INVITE")
    [ -n "$TOKEN" ] && [ -n "$PIN" ] && [ -n "$BRIDGE_PATH" ] || die "调试承载未能从接入码解出 token/pin/path"
    CLIENT_ARGS=(--token "$TOKEN" --pin "$PIN" --carrier "$CARRIER" --path "$BRIDGE_PATH" \
      --server "127.0.0.1:$PORT_CARRIER")
    ;;
esac

"$FRL" --config frl.toml tunnel add --client e2e-a --name t1 --kind tcp \
  --target "127.0.0.1:$PORT_ECHO" --port "$PORT_TUNNEL" >"$LOGS/tunnel-add.log" 2>&1 \
  || die "tunnel add 失败：$(cat "$LOGS/tunnel-add.log")"
ok "隧道 $PORT_TUNNEL → 127.0.0.1:$PORT_ECHO"

step "启动 echo / 服务端 / 客户端"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)

"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hit "http://127.0.0.1:$PORT_ADMIN/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪（/healthz 200）"

"$FRLC" "${CLIENT_ARGS[@]}" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(body "http://127.0.0.1:$PORT_ADMIN/metrics")
  # 以「会话在线」为准：隧道监听在客户端接入前就已就绪，只看 tunnels_running 会抢跑
  case "$metrics" in
    *"frl_sessions_online 1"*) break ;;
  esac
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
case "$(body "http://127.0.0.1:$PORT_ADMIN/metrics")" in
  *"frl_tunnels_running 1"*) ;;
  *) die "隧道未 running" ;;
esac
ok "客户端上线、隧道 running"

step "数据面：$BYTES 字节 × $CONNS 连接，按字节校验"
if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns "$CONNS" \
     >"$LOGS/bench.log" 2>&1; then
  die "bench 失败：$(tail -n 20 "$LOGS/bench.log")"
fi
grep -q '校验一致' "$LOGS/bench.log" || die "bench 未输出校验一致：$(tail -n 5 "$LOGS/bench.log")"
ok "$(grep '完成：' "$LOGS/bench.log" | tail -1)"

step "管理面与鉴权边界"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/api/overview");  [ "$code" = "401" ] || die "/api/overview 期望 401，实际 $code"
ok "未登录 /api/overview → 401"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/metrics");       [ "$code" = "200" ] || die "/metrics 期望 200，实际 $code"
case "$(body "http://127.0.0.1:$PORT_ADMIN/metrics")" in
  *"frl_up 1"*) : ;;
  *) die "/metrics 缺 frl_up" ;;
esac
ok "/metrics → 200 且含 frl_up"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/readyz");        [ "$code" = "200" ] || die "/readyz 期望 200，实际 $code"
ok "/readyz → 200"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/");              [ "$code" = "200" ] || die "GET / 期望 200，实际 $code"
ok "GET /（内嵌 UI）→ 200"

step "通过（carrier=$CARRIER，端口 $PORT_CARRIER/$PORT_TUNNEL/$PORT_ECHO）"
