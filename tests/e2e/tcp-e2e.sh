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
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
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
# curl 连不上时 -w 自己就输出 000，不要再 `|| echo 000`（会拼成 000000）
hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$1" 2>/dev/null || true; }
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
# 验收固定根路径：脚本里的 URL 都按根拼，不受默认 auto 入口前缀影响
path = "/"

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

step "启动 echo / 服务端"
# 管理面登录要口令；CLI 直接写库，所以必须在服务端启动前设好
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败：$(cat "$LOGS/pass.log")"
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建探针 API 令牌失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)

"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪（Bearer /v1/healthz 200）"

step "管理面登录：签发接入码与隧道"
admin_login || die "管理面登录失败"
INVITE=$(create_client e2e-a) || die "建客户端失败"
ok "接入码 ${#INVITE} 字符"

# 接入码只含 wss/httpupgrade/quic；调试承载（tls/ws/tcp）用裸 token + --pin/--path。
case "$CARRIER" in
  wss|httpupgrade|quic)
    CLIENT_ARGS=(--token "$INVITE" --server "127.0.0.1:$PORT_CARRIER")
    ;;
  *)
    TOKEN=$(invite_field t "$INVITE")
    PIN=$(invite_field pin "$INVITE")
    BRIDGE_PATH=$(invite_field p "$INVITE")
    [ -n "$TOKEN" ] && [ -n "$PIN" ] && [ -n "$BRIDGE_PATH" ] || die "调试承载未能从接入码解出 token/pin/path"
    CLIENT_ARGS=(--token "$TOKEN" --pin "$PIN" --carrier "$CARRIER" --path "$BRIDGE_PATH" \
      --server "127.0.0.1:$PORT_CARRIER")
    ;;
esac

create_tunnel e2e-a t1 tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL" >"$LOGS/tunnel-add.log" 2>&1 \
  || die "建隧道失败：$(cat "$LOGS/tunnel-add.log")"
ok "隧道 $PORT_TUNNEL → 127.0.0.1:$PORT_ECHO"

step "启动客户端"
# Git Bash（MSYS）会把以 / 开头的参数（--path /ws/<hex>）改写成 Windows 路径再传给
# 原生 exe；这里只对 frlc 调用局部禁用转换，curl 等仍依赖 MSYS 转换 /dev/null 等参数。
MSYS2_ARG_CONV_EXCL="*" "$FRLC" "${CLIENT_ARGS[@]}" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(v1_body "$ADMIN_BASE/v1/metrics")
  # 以「客户端在线」为准（同一客户端会持有多条会话，如 tcp 族 + udp 族，故按客户端去重）；
  # 隧道监听在客户端接入前就已就绪，只看 tunnels_running 会抢跑
  case "$metrics" in
    *"frl_clients_online 1"*) break ;;
  esac
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
case "$(v1_body "$ADMIN_BASE/v1/metrics")" in
  *"frl_tunnels_running 1"*) ;;
  *) die "隧道未 running" ;;
esac
ok "客户端上线、隧道 running"
wait_client_tunnels "$LOGS/client.log" 1 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"

step "数据面：$BYTES 字节 × $CONNS 连接，按字节校验"
if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns "$CONNS" \
     >"$LOGS/bench.log" 2>&1; then
  die "bench 失败：$(tail -n 20 "$LOGS/bench.log")"
fi
grep -q '校验一致' "$LOGS/bench.log" || die "bench 未输出校验一致：$(tail -n 5 "$LOGS/bench.log")"
ok "$(grep '完成：' "$LOGS/bench.log" | tail -1)"

step "会话延迟（RTT）：服务端旁路心跳实测"
# 服务端在回 Pong 后顺手发自己的 Ping，客户端回 Pong；首个数在会话建立时即产生。
# 这里只要「有值且合理」——真值取决于本机回环，不做时间断言（CI 上会抖）。
RTT=""
# 会话建立时就会探一次，正常首轮即有数；给到 15s 是为了容忍慢机器与一次丢包
#
# 取法用 `grep -o` 直接在整段 JSON 里捞第一个数值型 `rtt_ms`，**不要**按 `{` 拆对象：
# `/api/clients` 的元素里带嵌套对象（`policy`），`tr '{'` 会在嵌套的 `{` 处把行截断，
# 排在其后的 `rtt_ms` 就再也匹配不到（曾因此在 CI 上恒定失败）。
# `server-self` 的 `rtt_ms` 恒为 null（不是数字），所以第一个数值一定属于远端客户端。
for _ in $(seq 1 60); do
  # 首轮可能还是 null（grep 无匹配返回 1）：必须 `|| true`，否则 pipefail + set -e
  # 会在命令替换处直接退出，后面的重试循环永远走不到
  RTT=$(api GET /api/clients \
    | grep -o '"rtt_ms":[0-9][0-9]*' | head -1 | cut -d: -f2 || true)
  [ -n "$RTT" ] && break
  sleep 0.25
done
[ -n "$RTT" ] || die "客户端列表没有 rtt_ms：$(api GET /api/clients)"
[ "$RTT" -lt 60000 ] || die "rtt_ms 不合理：$RTT"
ok "/api/clients 客户端 e2e-a rtt_ms=${RTT}ms"
api GET /api/sessions | grep -q '"rtt_ms":[0-9]' || die "/api/sessions 缺 rtt_ms：$(api GET /api/sessions)"
ok "/api/sessions 逐会话也带 rtt_ms"

step "管理面与鉴权边界"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/api/overview");  [ "$code" = "401" ] || die "/api/overview 期望 401，实际 $code"
ok "未登录 /api/overview → 401"
# 旧免鉴权端点已移除：前缀内落到 JSON 404，不再回任何状态数据
for old_path in /healthz /readyz /metrics; do
  code=$(hit "http://127.0.0.1:$PORT_ADMIN$old_path")
  [ "$code" = "404" ] || die "旧免鉴权 $old_path 应已移除（404），实际 $code"
done
ok "旧免鉴权 /healthz、/readyz、/metrics → 404"
# /v1/* 只认 Bearer：无令牌、仅 Cookie 都是 401
code=$(hit "http://127.0.0.1:$PORT_ADMIN/v1/metrics");    [ "$code" = "401" ] || die "/v1/metrics 无令牌期望 401，实际 $code"
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 -b "$JAR" "$ADMIN_BASE/v1/metrics" 2>/dev/null || true)
[ "$code" = "401" ] || die "/v1/metrics 仅 Cookie 期望 401，实际 $code"
ok "/v1/metrics 无令牌 / 仅 Cookie → 401"
code=$(v1_hit "$ADMIN_BASE/v1/metrics");                  [ "$code" = "200" ] || die "Bearer /v1/metrics 期望 200，实际 $code"
case "$(v1_body "$ADMIN_BASE/v1/metrics")" in
  *"frl_up 1"*) : ;;
  *) die "/v1/metrics 缺 frl_up" ;;
esac
ok "Bearer /v1/metrics → 200 且含 frl_up"
code=$(v1_hit "$ADMIN_BASE/v1/readyz");                   [ "$code" = "200" ] || die "Bearer /v1/readyz 期望 200，实际 $code"
ok "Bearer /v1/readyz → 200"
code=$(hit "http://127.0.0.1:$PORT_ADMIN/");              [ "$code" = "200" ] || die "GET / 期望 200，实际 $code"
ok "GET /（内嵌 UI）→ 200"

step "通过（carrier=$CARRIER，端口 $PORT_CARRIER/$PORT_TUNNEL/$PORT_ECHO）"
