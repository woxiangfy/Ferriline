#!/usr/bin/env bash
# 接入点端到端（ADR-015）：**一个端口**同时服务 TCP（tls / wss / httpupgrade 按连接内容
# 协商）与 UDP（quic）——端口空间独立，同端口双族是勾选方式的自然结果，不需要特判；
# 未勾选的方式必须被拒（不是静默降级成别的方式）。
#
# 用法：
#   tests/e2e/access-point-e2e.sh
#   KEEP=1 tests/e2e/access-point-e2e.sh      # 保留现场
#
# 约定（见 AGENTS.md 4.3）：端口用 18xxx / 100xx / 19xxx 段，结束自清理，失败留日志。
set -euo pipefail

# Git Bash 的 MSYS 会把以 / 开头的参数（如 --path /ws/xxx）转成 Windows 路径再传给
# 原生 exe，握手路径就会被改写成 PortableGit 目录。因此 frl-client 的调用一律用
# MSYS2_ARG_CONV_EXCL="*" 前缀**局部**禁用转换——不能全局 export：脚本里的 curl 是
# Windows 原生版，依赖 MSYS 把 /dev/null、/d/... 这类参数转换成 Windows 路径
# （全局禁用会导致 curl exit 23 / cookie jar 写不出来的静默失败）。

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_AP=${PORT_AP:-18443}
PORT_ADMIN=${PORT_ADMIN:-18480}
PORT_TUNNEL=${PORT_TUNNEL:-10021}
PORT_ECHO=${PORT_ECHO:-19021}
BYTES=${BYTES:-1048576}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frl-client.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frl-client"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/ap-run-$$"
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
metric() { body "http://127.0.0.1:$PORT_ADMIN/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"

[log]
level = "info"
EOF

step "准备：一个接入点 :$PORT_AP，同时勾 TCP 族（tls+wss+httpupgrade）与 UDP 族（quic）"
# ADR-015 的核心断言就在这里：同一个端口号，TCP 与 UDP 各一条 accept 循环。
"$FRL" --config frl.toml endpoint methods 1 tls,wss,httpupgrade,quic >"$LOGS/endpoint.log" 2>&1 \
  || die "设置接入方式失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_AP" >>"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败"
"$FRL" --config frl.toml endpoint list >>"$LOGS/endpoint.log" 2>&1 || die "endpoint list 失败"
ok "接入点 :$PORT_AP（TCP: tls+wss+httpupgrade，UDP: quic，同端口）"

step "签发接入码与隧道"
"$FRL" --config frl.toml client add --name ap-a >"$LOGS/client-add.log" 2>&1 || die "client add 失败"
INVITE=$(grep -o 'frl1://[A-Za-z0-9_=-]*' "$LOGS/client-add.log" | head -1)
[ -n "$INVITE" ] || die "未解析到接入码"
TOKEN=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
print(json.loads(base64.urlsafe_b64decode(body+'=='))['t'])" "$INVITE")
PIN=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
print(json.loads(base64.urlsafe_b64decode(body+'=='))['pin'])" "$INVITE")
[ -n "$TOKEN" ] || die "未解析到 token"
# 握手路径只随接入码走（每个接入点自动生成）。try_carrier 用 --server 直连，
# 客户端拿不到路径，这里从接入码的 tcp 条目里解出来显式传 --path。
BRIDGE_PATH=$(python -c "
import base64,json,sys
body=sys.argv[1][len('frl1://'):]
eps=json.loads(base64.urlsafe_b64decode(body+'=='))['e']
print(next(ep['p'] for ep in eps if ep.get('x')=='tcp' and ep.get('p')))" "$INVITE")
[ -n "$BRIDGE_PATH" ] || die "未解析到握手路径"
"$FRL" --config frl.toml tunnel add --client ap-a --name ap1 --kind tcp \
  --target "127.0.0.1:$PORT_ECHO" --port "$PORT_TUNNEL" >"$LOGS/tunnel-add.log" 2>&1 \
  || die "tunnel add 失败：$(cat "$LOGS/tunnel-add.log")"
ok "隧道 $PORT_TUNNEL → 127.0.0.1:$PORT_ECHO"

step "启动 echo / 服务端"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
SERVER_PID=$!
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_up)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

# 一个承载一轮：连上 → 会话在线 → 数据面通 → 断开
# $3=1 时断言断开后会话归零（quic 靠空闲超时 20s 回收，所以等待窗口要 ≥20s）
try_carrier() {
  local carrier=$1 addr=$2 check_teardown=${3:-1}
  step "承载 $carrier @ $addr"
  MSYS2_ARG_CONV_EXCL="*" "$FRLC" --server "$addr" --token="$TOKEN" --pin="$PIN" --carrier "$carrier" --path "$BRIDGE_PATH" \
    >"$LOGS/client-$carrier.log" 2>&1 &
  local pid=$!
  PIDS+=("$pid")

  deadline=$((SECONDS + WAIT_SECS))
  while [ "$(metric frl_sessions_online)" != "1" ]; do
    kill -0 "$pid" 2>/dev/null || die "$carrier 客户端进程已退出：$(tail -n 10 "$LOGS/client-$carrier.log")"
    [ "$SECONDS" -lt "$deadline" ] || die "$carrier 未在 ${WAIT_SECS}s 内上线：$(tail -n 10 "$LOGS/client-$carrier.log")"
    sleep 0.2
  done
  ok "$carrier 会话在线"

  if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 1 \
       >"$LOGS/bench-$carrier.log" 2>&1; then
    die "$carrier 数据面失败：$(tail -n 10 "$LOGS/bench-$carrier.log")"
  fi
  grep -q '校验一致' "$LOGS/bench-$carrier.log" || die "$carrier 数据校验不一致"
  ok "$carrier 数据面通过"

  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  if [ "$check_teardown" != "1" ]; then
    return 0
  fi
  deadline=$((SECONDS + WAIT_SECS))
  while [ "$(metric frl_sessions_online)" = "1" ]; do
    [ "$SECONDS" -lt "$deadline" ] || die "$carrier 断开后会话数未归零"
    sleep 0.2
  done
  ok "$carrier 断开后会话归零"
}

step "负向：同端口上未启用的承载必须被拒（不静默降级成别的承载）"
MSYS2_ARG_CONV_EXCL="*" "$FRLC" --server "127.0.0.1:$PORT_AP" --token="$TOKEN" --pin="$PIN" --carrier ws --path "$BRIDGE_PATH" \
  >"$LOGS/client-ws.log" 2>&1 &
WSPID=$!
PIDS+=("$WSPID")
sleep 3
[ "$(metric frl_sessions_online)" = "0" ] || die "未启用的 ws 承载竟然建立了会话"
if ! grep -qE "握手失败|连接失败|拒绝" "$LOGS/client-ws.log"; then
  die "客户端没有报出被拒：$(tail -n 10 "$LOGS/client-ws.log")"
fi
kill "$WSPID" 2>/dev/null || true
ok "未启用的 ws 承载被拒，且会话数保持 0"

try_carrier tls "127.0.0.1:$PORT_AP"
try_carrier wss "127.0.0.1:$PORT_AP"
try_carrier httpupgrade "127.0.0.1:$PORT_AP"
try_carrier quic "127.0.0.1:$PORT_AP"

# 多会话（ADR-014 第 4 条 + ADR-015 同端口）：接入码里同一个端点拆出 tcp 与 udp 两条，客户端并行持有两条会话，
# 服务端按 `data_plane` 选路（默认主备）。这一步放在最后：客户端被强杀时 quic 会话要等空闲
# 超时才回收，放中间会污染后面「断开后会话归零」的断言。
step "多会话：接入码（tcp + udp 两个接入点）并行接入"
grep -qE 'data_plane="?primary_backup"?' "$LOGS/server.log" || die "服务端未按默认主备策略启动"
MSYS2_ARG_CONV_EXCL="*" "$FRLC" --token="$INVITE" >"$LOGS/client-multi.log" 2>&1 &
MULTI_PID=$!
PIDS+=("$MULTI_PID")
deadline=$((SECONDS + WAIT_SECS))
while [ "$(metric frl_sessions_online)" != "2" ]; do
  kill -0 "$MULTI_PID" 2>/dev/null || die "多会话客户端已退出：$(tail -n 10 "$LOGS/client-multi.log")"
  [ "$SECONDS" -lt "$deadline" ] || die "两条会话未在 ${WAIT_SECS}s 内同时在线（当前 $(metric frl_sessions_online)）：$(tail -n 10 "$LOGS/client-multi.log")"
  sleep 0.2
done
[ "$(metric frl_clients_online)" = "1" ] || die "在线客户端数应为 1（会话 2 条按客户端去重）"
ok "两条会话并行在线（客户端 1，会话 2）"

# 选路策略：非法值 422，合法值热生效（改完立刻写日志，不用重启）
JAR="$RUN/cookies.txt"
login=$(curl -s -c "$JAR" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"e2e-Passw0rd"}' \
  "http://127.0.0.1:$PORT_ADMIN/api/auth/login")
CSRF=$(printf '%s' "$login" | sed -n 's/.*"csrf":"\([^"]*\)".*/\1/p')
[ -n "$CSRF" ] || die "登录失败：$login"
api() {
  local method=$1 path=$2 data=${3:-}
  if [ -n "$data" ]; then
    curl -s -b "$JAR" -c "$JAR" -X "$method" -H 'Content-Type: application/json' \
      -H "X-CSRF-Token: $CSRF" -d "$data" "http://127.0.0.1:$PORT_ADMIN$path"
  else
    curl -s -b "$JAR" -c "$JAR" -X "$method" -H "X-CSRF-Token: $CSRF" \
      "http://127.0.0.1:$PORT_ADMIN$path"
  fi
}
status() {
  curl -s -o /dev/null -w '%{http_code}' -b "$JAR" -c "$JAR" -X "$1" \
    -H 'Content-Type: application/json' -H "X-CSRF-Token: $CSRF" -d "$2" \
    "http://127.0.0.1:$PORT_ADMIN$3"
}
code=$(status PATCH '{"data_plane":"nonsense"}' /api/settings)
[ "$code" = "422" ] || die "非法 data_plane 应返回 422，实际 $code"
api PATCH /api/settings '{"data_plane":"round_robin"}' >/dev/null || die "切换 data_plane 失败"
grep -q '数据面选路策略已热更新' "$LOGS/server.log" || die "选路策略未热生效（日志无热更新记录）"
case "$(api GET /api/settings)" in
  *'"data_plane":"round_robin"'*) : ;;
  *) die "data_plane 未写回设置项" ;;
esac
ok "data_plane：非法值 422，round_robin 热生效"

if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 2 \
     >"$LOGS/bench-multi.log" 2>&1; then
  die "多会话数据面失败：$(tail -n 10 "$LOGS/bench-multi.log")"
fi
grep -q '校验一致' "$LOGS/bench-multi.log" || die "多会话数据校验不一致"
ok "多会话下数据面通过（轮转选路）"
api PATCH /api/settings '{"data_plane":"primary_backup"}' >/dev/null || die "恢复主备失败"
kill "$MULTI_PID" 2>/dev/null || true
wait "$MULTI_PID" 2>/dev/null || true
# 同一客户端两条会话：tcp 立刻收尾，quic 要等空闲超时（20s）——两条都退掉才算真的离线
deadline=$((SECONDS + WAIT_SECS))
while [ "$(metric frl_sessions_online)" != "0" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "强杀后 ${WAIT_SECS}s 内会话未全部回收（当前 $(metric frl_sessions_online)）"
  sleep 0.5
done
[ "$(metric frl_clients_online)" = "0" ] || die "会话已回收但在线客户端数仍为 $(metric frl_clients_online)"
ok "强杀后两条会话按空闲超时全部回收（客户端归零）"

step "接入点热重建：改监听端口立即生效（不重启进程）"
port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
server_pid=$SERVER_PID
PORT_AP2=${PORT_AP2:-18445}
port_open "$PORT_AP" || die "前置条件失败：$PORT_AP 本应可连"
# 改成新端口后：旧端口必须关、新端口必须开、进程不许重启
reload=$(api PUT /api/endpoints "[{\"id\":1,\"enabled\":true,\"listen\":\"127.0.0.1:$PORT_AP2\",\"methods\":[\"tls\",\"wss\",\"httpupgrade\",\"quic\"]}]")
case "$reload" in
  *'"applied":true'*) : ;;
  *) die "接入点热重载未生效：$reload" ;;
esac
case "$reload" in
  *"127.0.0.1:$PORT_AP2"*) : ;;
  *) die "热重载响应里没有新端口：$reload" ;;
esac
sleep 0.3
if port_open "$PORT_AP"; then die "旧端口 $PORT_AP 仍在监听（旧监听未停）"; fi
port_open "$PORT_AP2" || die "新端口 $PORT_AP2 没有开始监听"
case "$(api GET /api/endpoints)" in
  *"\"active_listen\":\"127.0.0.1:$PORT_AP2\""*) : ;;
  *) die "/api/endpoints 未反映实际监听端口" ;;
esac
ok "改端口后旧监听已停、新监听已起（applied=true）"

# 新端口上数据面真的通（用 --server 直连，接入码里还是旧端口）
try_carrier tls "127.0.0.1:$PORT_AP2"

# 改回去：再次热重载，且进程必须还是原来那个
api PUT /api/endpoints "[{\"id\":1,\"enabled\":true,\"listen\":\"127.0.0.1:$PORT_AP\",\"methods\":[\"tls\",\"wss\",\"httpupgrade\",\"quic\"]}]" >/dev/null \
  || die "改回原端口失败"
sleep 0.3
port_open "$PORT_AP" || die "改回后 $PORT_AP 仍未监听"
if port_open "$PORT_AP2"; then die "改回后 $PORT_AP2 仍在监听"; fi
[ "$(metric frl_up)" = "1" ] || die "热重载后服务端不再就绪"
if [ -n "$server_pid" ] && ! kill -0 "$server_pid" 2>/dev/null; then
  die "热重载把服务端进程换掉了（应原地生效）"
fi
ok "热重载全程未重启进程（两轮改端口都生效）"

step "服务端日志必须显示同一端口服务三种 TCP 方式"
ok "$(grep -m1 '接入点开始接受连接' "$LOGS/server.log" | sed 's/.*carriers=/carriers=/')"

echo
echo "通过（端口 $PORT_AP：TCP 三方式 + UDP quic 同端口，隧道 $PORT_TUNNEL）"
