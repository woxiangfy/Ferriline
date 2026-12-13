#!/usr/bin/env bash
# 数据面国家黑白名单（Geo）端到端：判定语义、指标、库缺失与损坏的失败语义。
#
# 用法：tests/e2e/geo-e2e.sh
#       KEEP=1 tests/e2e/geo-e2e.sh     # 保留现场（临时目录与日志）
#
# 约定（见 AGENTS.md 4.3）：端口 18xxx（管理面/接入点）、10xxx（隧道）、19xxx（echo），
# 结束自清理，失败留日志并返回非 0。
#
# 夹具把 127.0.0.0/8 标成 XK，因此本机来源（127.0.0.1）可被 allow / deny 精确命中。
# 设计见 docs/implementation-plan/11-geo-ip-acl.md。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

WAIT_SECS=${WAIT_SECS:-30}
PORT_ADMIN=${PORT_ADMIN:-18081}
PORT_CARRIER=${PORT_CARRIER:-18082}
PORT_ECHO=${PORT_ECHO:-19021}
# 端口区间默认 10000-20000，隧道对外端口取 1002x
PORT_TCP_DENY=${PORT_TCP_DENY:-10021}
PORT_TCP_ALLOW=${PORT_TCP_ALLOW:-10022}
PORT_TCP_OTHER=${PORT_TCP_OTHER:-10023}
PORT_UDP_DENY=${PORT_UDP_DENY:-10024}
PORT_UDP_ALLOW=${PORT_UDP_ALLOW:-10025}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frl-client.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frl-client"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/geo-run-$$"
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
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
# 验收固定根路径：脚本里的 URL 都按根拼，不受默认 auto 入口前缀影响
path = "/"

[log]
level = "info"
EOF

step "准备：GeoIP 夹具（127.0.0.0/8 → XK）"
mkdir -p data/geoip
cat > data/geoip/country-v4.csv <<'EOF'
start_ip,end_ip,country_code
127.0.0.0,127.0.0.255,XK
EOF
# 状态查询与格式校验：库可用、行数正确
"$FRL" --config frl.toml geoip reload >"$LOGS/geoip-reload-ok.log" 2>&1 \
  || die "geoip reload 失败：$(cat "$LOGS/geoip-reload-ok.log")"
grep -q 'v4=1' "$LOGS/geoip-reload-ok.log" || die "geoip reload 未报告 v4 行数"
ok "库已加载（v4=1）"

"$FRL" --config frl.toml endpoint methods 1 wss >"$LOGS/endpoint.log" 2>&1 || die "设置接入方式失败"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_CARRIER" >>"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败"

step "启动 echo / 服务端"
# 管理面登录要口令；CLI 直接写库，所以必须在服务端启动前设好
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败：$(cat "$LOGS/pass.log")"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" --udp >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo-tcp.log" 2>&1 &
PIDS+=($!)

"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
SERVER_PID=$!
PIDS+=($SERVER_PID)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hit "http://127.0.0.1:$PORT_ADMIN/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

step "管理面登录：签发接入码与 5 条隧道"
. "$ROOT/tests/e2e/lib/admin.sh"
admin_login || die "管理面登录失败"
INVITE=$(create_client geo-a) || die "建客户端失败"
[ -n "$INVITE" ] || die "未解析到接入码"

# 小写也接受，落库归一成大写（写入前校验）
create_tunnel geo-a tcp-deny tcp "127.0.0.1:$PORT_ECHO" "$PORT_TCP_DENY" \
  '"deny_countries":"xk"' >"$LOGS/tunnel-deny.log" 2>&1 \
  || die "新增 deny 隧道失败：$(cat "$LOGS/tunnel-deny.log")"
create_tunnel geo-a tcp-allow tcp "127.0.0.1:$PORT_ECHO" "$PORT_TCP_ALLOW" \
  '"allow_countries":"XK"' >"$LOGS/tunnel-allow.log" 2>&1 || die "新增 allow 隧道失败"
create_tunnel geo-a tcp-other tcp "127.0.0.1:$PORT_ECHO" "$PORT_TCP_OTHER" \
  '"allow_countries":"CN"' >"$LOGS/tunnel-other.log" 2>&1 || die "新增 allow=CN 隧道失败"
create_tunnel geo-a udp-deny udp "127.0.0.1:$PORT_ECHO" "$PORT_UDP_DENY" \
  '"deny_countries":"XK"' >"$LOGS/tunnel-udp-deny.log" 2>&1 || die "新增 UDP deny 隧道失败"
create_tunnel geo-a udp-allow udp "127.0.0.1:$PORT_ECHO" "$PORT_UDP_ALLOW" \
  '"allow_countries":"XK"' >"$LOGS/tunnel-udp-allow.log" 2>&1 || die "新增 UDP allow 隧道失败"
"$FRL" --config frl.toml tunnel list >"$LOGS/tunnel-list.log" 2>&1 || die "tunnel list 失败"
grep -q 'allow=XK' "$LOGS/tunnel-list.log" || die "列表未展示国家名单：$(cat "$LOGS/tunnel-list.log")"
ok "5 条隧道（小写 xk 已归一为 XK）"

step "启动客户端"

"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_CARRIER" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(body "http://127.0.0.1:$PORT_ADMIN/metrics")
  # 会话上线与隧道 running 是两个时刻，只等其中一个会抢跑（见 sni-e2e.sh 同款注释）
  # 在线数按客户端去重：同一客户端并行持有 tcp 族与 udp 族两条会话
  ready=0
  case "$metrics" in
    *"frl_clients_online 1"*) ready=$((ready + 1)) ;;
  esac
  case "$metrics" in
    *"frl_tunnels_running 5"*) ready=$((ready + 1)) ;;
  esac
  if [ "$ready" -eq 2 ]; then break; fi
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线或 5 条隧道未 running：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
ok "客户端上线、5 条隧道 running"
wait_client_tunnels "$LOGS/client.log" 5 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"

step "TCP：deny 命中拒绝 / allow 命中放行 / 未命中拒绝"
if "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP_DENY" --bytes 4096 --conns 1 \
     >"$LOGS/bench-deny.log" 2>&1; then
  die "deny_countries=XK 仍然转发了数据：$(tail -n 5 "$LOGS/bench-deny.log")"
fi
ok "deny 命中 → 连接被拒"
if ! "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP_ALLOW" --bytes 65536 --conns 2 \
     >"$LOGS/bench-allow.log" 2>&1; then
  die "allow_countries=XK 被误拒：$(tail -n 10 "$LOGS/bench-allow.log")"
fi
grep -q '校验一致' "$LOGS/bench-allow.log" || die "allow 隧道未输出校验一致"
ok "allow 命中 → 正常转发（$(grep '完成：' "$LOGS/bench-allow.log" | tail -1)）"
if "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP_OTHER" --bytes 4096 --conns 1 \
     >"$LOGS/bench-other.log" 2>&1; then
  die "allow_countries=CN 对 127.0.0.1 仍然放行"
fi
ok "allow 未命中 → 拒绝"

step "UDP：逐包判定"
if "$FRL" --config frl.toml udp-bench --addr "127.0.0.1:$PORT_UDP_DENY" --count 3 \
     >"$LOGS/udp-bench-deny.log" 2>&1; then
  die "UDP deny_countries=XK 仍然回包"
fi
ok "UDP deny 命中 → 丢包"
if ! "$FRL" --config frl.toml udp-bench --addr "127.0.0.1:$PORT_UDP_ALLOW" --count 20 \
     >"$LOGS/udp-bench-allow.log" 2>&1; then
  die "UDP allow_countries=XK 被误拒：$(tail -n 10 "$LOGS/udp-bench-allow.log")"
fi
ok "UDP allow 命中 → 正常回包"

step "指标与审计"
metrics=$(body "http://127.0.0.1:$PORT_ADMIN/metrics")
case "$metrics" in
  *"frl_geo_db_ok 1"*) ;;
  *) die "/metrics 缺 frl_geo_db_ok 1" ;;
esac
case "$metrics" in
  *'frl_geo_db_rows{family="v4"} 1'*) ;;
  *) die "/metrics 缺 frl_geo_db_rows{v4}" ;;
esac
case "$metrics" in
  *"frl_geo_denied_total 0"*) die "拒绝计数没有增长：frl_geo_denied_total=0" ;;
  *"frl_geo_denied_total"*) ;;
  *) die "/metrics 缺 frl_geo_denied_total" ;;
esac
ok "指标就绪（db_ok / rows / denied_total）"

step "失败语义：库缺失时拒绝启动"
kill "$SERVER_PID" 2>/dev/null || true
wait "$SERVER_PID" 2>/dev/null || true
mv data/geoip/country-v4.csv data/geoip/country-v4.csv.off
set +e
timeout 20 "$FRL" --config frl.toml server >"$LOGS/server-nogeo.log" 2>&1
code=$?
set -e
[ "$code" -ne 0 ] || die "库缺失时服务端仍然启动了"
grep -q 'GeoIP 库不可用' "$LOGS/server-nogeo.log" || die "启动失败但未报告 GeoIP 原因"
ok "库缺失 → 非零退出且报出原因"
mv data/geoip/country-v4.csv.off data/geoip/country-v4.csv

step "失败语义：库损坏时 reload 报错（不静默）"
cat > data/geoip/country-v4.csv <<'EOF'
203.0.113.0,203.0.113.255,CN
not-an-ip,also-not,XX
EOF
set +e
"$FRL" --config frl.toml geoip reload >"$LOGS/geoip-reload-bad.log" 2>&1
code=$?
set -e
[ "$code" -ne 0 ] || die "损坏的库仍然校验通过"
grep -q '无法解析' "$LOGS/geoip-reload-bad.log" || die "未报出解析错误：$(cat "$LOGS/geoip-reload-bad.log")"
ok "损坏库 → reload 非零退出并报出解析错误"

step "通过（端口 $PORT_CARRIER/$PORT_TCP_DENY-$PORT_UDP_ALLOW/$PORT_ECHO）"
