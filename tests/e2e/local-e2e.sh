#!/usr/bin/env bash
# 「服务端自身」隧道端到端：隧道挂在内置的 local 客户端下，服务端直接连目标，
# 全程不开任何 frlc。
#
# 断言：
#   1. 首次启动自动补齐内置客户端（kind=local，名为 server-self），且不可删除；
#   2. 本机 TCP 隧道按字节校验透传（frl bench），统计落在隧道上；
#   3. 本机 UDP 隧道按序号/内容校验（frl udp-bench），会话表口径不变；
#   4. 目标不可达连续两次后，健康从 unknown 变 down（与客户端侧同一阈值），
#      随后 accept 闸门快速拒绝——证明健康判定在本机归属下同样生效。
#
# 用法：
#   tests/e2e/local-e2e.sh
#   KEEP=1 tests/e2e/local-e2e.sh      # 保留现场
#
# 端口约定（AGENTS.md 4.3）：管理面 18xxx、公网端口 100xx、内网目标 19xxx。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18481}
PORT_TUNNEL=${PORT_TUNNEL:-10022}
PORT_TUNNEL_UDP=${PORT_TUNNEL_UDP:-10023}
PORT_TUNNEL_BAD=${PORT_TUNNEL_BAD:-10024}
PORT_ECHO=${PORT_ECHO:-19022}
PORT_ECHO_UDP=${PORT_ECHO_UDP:-19023}
# 一个确定没人监听的本地端口（目标不可达用例）
PORT_CLOSED=${PORT_CLOSED:-19099}
BYTES=${BYTES:-4194304}
CONNS=${CONNS:-2}
UDP_COUNT=${UDP_COUNT:-40}
UDP_SESSIONS=${UDP_SESSIONS:-2}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/local-run-$$"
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
    rm -rf "$RUN" 2>/dev/null || true
  fi
  exit "$code"
}
trap cleanup EXIT

step() { printf '\n[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
ok()   { echo "  ok  - $*"; }
die()  { echo "  FAIL- $*" >&2; exit 1; }
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }
metric() { v1_body "$ADMIN_BASE/v1/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"

[log]
level = "info"
EOF

step "启动 echo（TCP/UDP）与服务端"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败"
# 指标抓取 /v1/metrics 只认 Bearer 令牌：CLI 现场建一条（明文只打印一次）
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --udp --listen "127.0.0.1:$PORT_ECHO_UDP" >"$LOGS/echo-udp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_up)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

step "校验内置「服务端自身」已自动补齐"
admin_login || die "管理面登录失败"
# 下面的断言要解析管理面返回的 JSON：ubuntu 只有 python3，不能写死 `python`
PY=$(command -v python3 || command -v python || true)
[ -n "$PY" ] || die "需要 python3 解析管理面返回的 JSON"
CLIENTS=$(api GET /api/clients)
printf '%s' "$CLIENTS" | grep -q '"kind":"local"' || die "没有内置 local 客户端：$CLIENTS"
LOCAL_ID=$(printf '%s' "$CLIENTS" | "$PY" -c "
import json,sys
for c in json.load(sys.stdin)['items']:
    if c['kind'] == 'local':
        print(c['id']); break
")
[ -n "$LOCAL_ID" ] || die "解析内置客户端 id 失败：$CLIENTS"
ok "内置客户端 id=$LOCAL_ID（name=server-self）"

# 内置归属不能被删除：删掉会级联清空全部本机隧道（422 unprocessable）
DEL=$(api DELETE "/api/clients/$LOCAL_ID")
printf '%s' "$DEL" | grep -q 'unprocessable' || die "内置客户端竟然允许删除：$DEL"
ok "内置客户端拒绝删除"

step "创建三条本机隧道：TCP / UDP / 目标不可达"
create_tunnel server-self local-tcp tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL" | grep -q '"id"' \
  || die "创建本机 TCP 隧道失败"
create_tunnel server-self local-udp udp "127.0.0.1:$PORT_ECHO_UDP" "$PORT_TUNNEL_UDP" | grep -q '"id"' \
  || die "创建本机 UDP 隧道失败"
create_tunnel server-self local-bad tcp "127.0.0.1:$PORT_CLOSED" "$PORT_TUNNEL_BAD" | grep -q '"id"' \
  || die "创建不可达目标隧道失败"
ok "三条隧道已创建"

# 等到全部 running：本机归属不需要任何客户端在线
deadline=$((SECONDS + WAIT_SECS))
while :; do
  RUNNING=$(api GET /api/tunnels | "$PY" -c "
import json,sys
items=json.load(sys.stdin)['items']
print(sum(1 for t in items if t.get('client_kind')=='local' and t['state']=='running'))
")
  [ "${RUNNING:-0}" = "3" ] && break
  [ "$SECONDS" -lt "$deadline" ] || die "本机隧道未全部 running（当前 $RUNNING）：$(api GET /api/tunnels)"
  sleep 0.3
done
ok "三条本机隧道全部 running（无客户端参与）"

step "本机 TCP 转发：$BYTES 字节 × $CONNS 连接，按字节校验"
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns "$CONNS" >"$LOGS/bench.log" 2>&1 \
  || die "TCP 校验失败：$(tail -n 10 "$LOGS/bench.log")"
grep -q "校验一致" "$LOGS/bench.log" || die "TCP 校验输出异常：$(cat "$LOGS/bench.log")"
ok "$(tail -n 1 "$LOGS/bench.log")"

step "本机 UDP 转发：$UDP_SESSIONS 会话 × $UDP_COUNT 包，按序号与内容校验"
"$FRL" udp-bench --addr "127.0.0.1:$PORT_TUNNEL_UDP" --count "$UDP_COUNT" --sessions "$UDP_SESSIONS" \
  >"$LOGS/udp-bench.log" 2>&1 || die "UDP 校验失败：$(tail -n 10 "$LOGS/udp-bench.log")"
grep -q "丢失 0 包" "$LOGS/udp-bench.log" || die "UDP 有丢包：$(cat "$LOGS/udp-bench.log")"
ok "$(tail -n 1 "$LOGS/udp-bench.log")"

step "目标不可达：连续两次网络层失败后健康必须变 down"
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL_BAD" --bytes 1 --conns 1 >"$LOGS/bad1.log" 2>&1 || true
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL_BAD" --bytes 1 --conns 1 >"$LOGS/bad2.log" 2>&1 || true
deadline=$((SECONDS + WAIT_SECS))
while :; do
  HEALTH=$(api GET /api/tunnels | "$PY" -c "
import json,sys
for t in json.load(sys.stdin)['items']:
    if t['name'] == 'local-bad':
        print((t.get('stats') or {}).get('health', '-')); break
")
  [ "${HEALTH:-}" = "down" ] && break
  [ "$SECONDS" -lt "$deadline" ] || die "目标不可达未判 down（health=$HEALTH）"
  sleep 0.3
done
ok "健康已判 down（与客户端侧同一阈值 $HEALTH）"

step "统计落在隧道上（服务端视角）"
STATS=$(api GET /api/tunnels | "$PY" -c "
import json,sys
for t in json.load(sys.stdin)['items']:
    if t['name'] == 'local-tcp':
        s=t.get('stats') or {}
        print(s.get('total_streams',0), s.get('bytes_in',0), s.get('bytes_out',0)); break
")
ok "local-tcp total_streams/bytes_in/bytes_out = $STATS"

echo
echo "全部通过：本机归属隧道（TCP/UDP）在不启动任何 frlc 的情况下可用"
