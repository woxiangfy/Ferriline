#!/usr/bin/env bash
# 端到端冒烟：IPv6 双栈监听（F3，2026-12-19）
#
# 验证三件事：
#   1. 接入点监听 `[::]:PORT`（双栈）时，客户端经 `[::1]` 接入（wss 承载）成功；
#   2. 隧道公网端口默认双栈：同一条 TCP 隧道同时在 `[::1]` 与 `127.0.0.1` 上 bench 校验一致；
#   3. 客户端可转发到 IPv6 内网目标（`::1`）：公网侧经 IPv4 进入，客户端连 `::1` 目标回显一致。
#
# 用法：tests/e2e/ipv6-e2e.sh        KEEP=1 保留现场
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

BYTES=${BYTES:-4194304}
CONNS=${CONNS:-2}
WAIT_SECS=${WAIT_SECS:-30}
PORT_AP=${PORT_AP:-18031}
PORT_ADMIN=${PORT_ADMIN:-18090}
PORT_TUNNEL=${PORT_TUNNEL:-10042}
PORT_ECHO=${PORT_ECHO:-19042}
PORT_TUNNEL6=${PORT_TUNNEL6:-10043}
PORT_ECHO6=${PORT_ECHO6:-19043}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/ipv6-run-$$"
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

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"

[log]
level = "info"
EOF

step "准备接入点：[::]:$PORT_AP（双栈，wss）"
"$FRL" --config frl.toml endpoint methods 1 wss >"$LOGS/endpoint.log" 2>&1 \
  || die "设置接入方式失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml endpoint listen 1 "[::]:$PORT_AP" >>"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml endpoint list >>"$LOGS/endpoint.log" 2>&1 || die "endpoint list 失败"
ok "access-point=[::]:$PORT_AP（wss）"

step "启动 echo（IPv4 与 IPv6 各一个）/ 服务端"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败：$(cat "$LOGS/pass.log")"
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-v6-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建探针 API 令牌失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --listen "[::1]:$PORT_ECHO6" >"$LOGS/echo6.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
grep -q "echo 已监听 127.0.0.1:$PORT_ECHO" "$LOGS/echo.log" || die "IPv4 echo 未就绪：$(cat "$LOGS/echo.log")"
grep -q "echo 已监听 \[::1\]:$PORT_ECHO6" "$LOGS/echo6.log" || die "IPv6 echo 未就绪：$(cat "$LOGS/echo6.log")"
ok "服务端就绪（Bearer /v1/healthz 200）；echo v4/v6 已监听"

step "管理面登录：签发接入码与隧道"
admin_login || die "管理面登录失败"
INVITE=$(create_client e2e-v6) || die "建客户端失败"
ok "接入码 ${#INVITE} 字符"

create_tunnel e2e-v6 t1 tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL" >"$LOGS/tunnel-add.log" 2>&1 \
  || die "建隧道失败：$(cat "$LOGS/tunnel-add.log")"
# IPv6 目标（`::1`）带冒号，不能走 lib/admin.sh 的 `host:port` 拆分：直接发 JSON
api POST /api/tunnels \
  "{\"client_name\":\"e2e-v6\",\"name\":\"t6\",\"kind\":\"tcp\",\"target_host\":\"::1\",\"target_port\":$PORT_ECHO6,\"public_port\":$PORT_TUNNEL6}" \
  >"$LOGS/tunnel6-add.log" 2>&1 || die "建 IPv6 目标隧道失败：$(cat "$LOGS/tunnel6-add.log")"
case "$(cat "$LOGS/tunnel6-add.log")" in
  *'"t6"'*) ;;
  *) die "建 IPv6 目标隧道返回异常：$(cat "$LOGS/tunnel6-add.log")" ;;
esac
ok "隧道 t1 公网 $PORT_TUNNEL → 127.0.0.1:$PORT_ECHO；t6 公网 $PORT_TUNNEL6 → [::1]:$PORT_ECHO6"

step "启动客户端：经 [::1]:$PORT_AP 接入"
MSYS2_ARG_CONV_EXCL="*" "$FRLC" --token "$INVITE" --server "[::1]:$PORT_AP" \
  >"$LOGS/client.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(v1_body "$ADMIN_BASE/v1/metrics")
  case "$metrics" in
    *"frl_clients_online 1"*) break ;;
  esac
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
case "$(v1_body "$ADMIN_BASE/v1/metrics")" in
  *"frl_tunnels_running 2"*) ;;
  *) die "隧道未全部 running：$(v1_body "$ADMIN_BASE/v1/metrics" | grep 'frl_tunnels_running' || true)" ;;
esac
ok "客户端经 IPv6 上线、两条隧道 running"
wait_client_tunnels "$LOGS/client.log" 2 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"

step "双栈：同一条隧道在 [::1] 与 127.0.0.1 上都转发正确"
if ! "$FRL" --config frl.toml bench --addr "[::1]:$PORT_TUNNEL" --bytes "$BYTES" --conns "$CONNS" \
     >"$LOGS/bench-v6.log" 2>&1; then
  die "IPv6 公网 bench 失败：$(tail -n 20 "$LOGS/bench-v6.log")"
fi
grep -q '校验一致' "$LOGS/bench-v6.log" || die "IPv6 公网 bench 未校验一致：$(tail -n 5 "$LOGS/bench-v6.log")"
ok "IPv6 公网侧：$(grep '完成：' "$LOGS/bench-v6.log" | tail -1)"

if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns "$CONNS" \
     >"$LOGS/bench-v4.log" 2>&1; then
  die "IPv4 公网 bench 失败：$(tail -n 20 "$LOGS/bench-v4.log")"
fi
grep -q '校验一致' "$LOGS/bench-v4.log" || die "IPv4 公网 bench 未校验一致：$(tail -n 5 "$LOGS/bench-v4.log")"
ok "IPv4 公网侧（同一端口双栈）：$(grep '完成：' "$LOGS/bench-v4.log" | tail -1)"

step "IPv6 内网目标：公网走 IPv4，客户端连 [::1]:$PORT_ECHO6"
if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL6" --bytes "$BYTES" --conns "$CONNS" \
     >"$LOGS/bench-target-v6.log" 2>&1; then
  die "IPv6 目标 bench 失败：$(tail -n 20 "$LOGS/bench-target-v6.log")"
fi
grep -q '校验一致' "$LOGS/bench-target-v6.log" || die "IPv6 目标 bench 未校验一致：$(tail -n 5 "$LOGS/bench-target-v6.log")"
ok "IPv6 目标侧：$(grep '完成：' "$LOGS/bench-target-v6.log" | tail -1)"

echo
echo "全部通过：IPv6 双栈监听 / 客户端 IPv6 接入 / IPv6 目标转发"
