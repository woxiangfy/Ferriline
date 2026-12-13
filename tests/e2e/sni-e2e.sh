#!/usr/bin/env bash
# 端到端：SNI 分流（不做 TLS 终结）+ 隧道级 ACL / 健康检查的回归。
#
# 断言的四件事：
#   1. 同一条端口上，两个域名分别被路由到各自的隧道（计数器各记各的）；
#   2. 未匹配的 server_name / 不发 ClientHello 的连接被丢弃，不落到任何隧道；
#   3. 加了 allow_cidrs 的隧道，本机（127.0.0.1）不在白名单时被拒；
#   4. **ACL 对 sni 与 udp 同样生效**：策略只在 tcp accept 循环里判断的话，
#      这两类隧道会「配了等于没配」，所以本脚本对三种类型各断言一次。
#
# 用法：tests/e2e/sni-e2e.sh [KEEP=1]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

CARRIER=${CARRIER:-tls}
PORT_ADMIN=${PORT_ADMIN:-18081}
PORT_SNI=${PORT_SNI:-18443}
PORT_ECHO=${PORT_ECHO:-19012}
PORT_TCP=${PORT_TCP:-10012}
PORT_TCP2=${PORT_TCP2:-10013}
PORT_DEAD=${PORT_DEAD:-10014}
PORT_SNI_GUARD=${PORT_SNI_GUARD:-18444}
PORT_UDP=${PORT_UDP:-10015}
PORT_UDP_GUARD=${PORT_UDP_GUARD:-10016}
PORT_UDP_ECHO=${PORT_UDP_ECHO:-19013}
PORT_NOBODY=${PORT_NOBODY:-19999}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frl-client.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frl-client"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/sni-$$"
LOGS="$RUN/logs"
mkdir -p "$LOGS"

PIDS=()
cleanup() {
  local code=$?
  for pid in "${PIDS[@]:-}"; do [ -n "${pid:-}" ] && kill "$pid" 2>/dev/null || true; done
  sleep 0.5
  for pid in "${PIDS[@]:-}"; do [ -n "${pid:-}" ] && kill -9 "$pid" 2>/dev/null || true; done
  if [ "$code" -ne 0 ]; then
    echo "---- 失败现场：$RUN（日志见 logs/）----" >&2
    for f in "$LOGS"/*.log; do [ -f "$f" ] || continue; echo "== $(basename "$f")" >&2; tail -n 15 "$f" >&2; done
  fi
  if [ "${KEEP:-0}" = "1" ] || [ "$code" -ne 0 ]; then echo "保留：$RUN" >&2; else rm -rf "$RUN"; fi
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
level = "debug"
EOF

step "接入点承载 $CARRIER（ADR-015/016：方式跟着接入点走，路径服务器级）"
case "$CARRIER" in
  wss|httpupgrade|quic) ENDPOINT_METHODS="$CARRIER" ;;
  *) ENDPOINT_METHODS="$CARRIER,wss" ;;
esac
"$FRL" --config frl.toml endpoint methods 1 "$ENDPOINT_METHODS" >"$LOGS/endpoint.log" 2>&1 \
  || die "设置接入方式失败：$(cat "$LOGS/endpoint.log")"

step "启动 echo / 服务端"
# 管理面登录要口令；CLI 直接写库，所以必须在服务端启动前设好
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败：$(cat "$LOGS/pass.log")"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --udp --listen "127.0.0.1:$PORT_UDP_ECHO" >"$LOGS/echo-udp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hit "http://127.0.0.1:$PORT_ADMIN/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

step "管理面登录：签发接入码与隧道"
. "$ROOT/tests/e2e/lib/admin.sh"
admin_login || die "管理面登录失败"
INVITE=$(create_client sni-a) || die "建客户端失败"
[ -n "$INVITE" ] || die "未解析到接入码"

# 调试承载（tls/ws/tcp）不在接入码里，用裸 token + --pin/--path 启动
case "$CARRIER" in
  wss|httpupgrade|quic)
    CLIENT_ARGS=(--token "$INVITE" --server "127.0.0.1:8024")
    ;;
  *)
    TOKEN=$(invite_field t "$INVITE")
    PIN=$(invite_field pin "$INVITE")
    BRIDGE_PATH=$(invite_field p "$INVITE")
    [ -n "$TOKEN" ] && [ -n "$PIN" ] && [ -n "$BRIDGE_PATH" ] || die "调试承载未能从接入码解出 token/pin/path"
    CLIENT_ARGS=(--token "$TOKEN" --pin "$PIN" --carrier "$CARRIER" --path "$BRIDGE_PATH" \
      --server "127.0.0.1:8024")
    ;;
esac

create_tunnel sni-a alpha sni "127.0.0.1:$PORT_ECHO" "$PORT_SNI" \
  '"sni_host":"alpha.example.com"' >"$LOGS/t1.log" 2>&1 \
  || die "新增 sni 隧道失败：$(cat "$LOGS/t1.log")"
create_tunnel sni-a beta sni "127.0.0.1:$PORT_ECHO" "$PORT_SNI" \
  '"sni_host":"beta.example.com"' >"$LOGS/t2.log" 2>&1 \
  || die "新增第二条 sni 隧道失败（同端口应允许）：$(cat "$LOGS/t2.log")"
ok "两条 sni 隧道共用 :$PORT_SNI"

# 对照组：普通 tcp 隧道 + 只放行 10.0.0.0/8 的 ACL 隧道
create_tunnel sni-a plain tcp "127.0.0.1:$PORT_ECHO" "$PORT_TCP" >"$LOGS/t3.log" 2>&1 \
  || die "新增 tcp 隧道失败"
create_tunnel sni-a guarded tcp "127.0.0.1:$PORT_ECHO" "$PORT_TCP2" \
  '"allow_cidrs":"10.0.0.0/8"' >"$LOGS/t4.log" 2>&1 \
  || die "新增 ACL 隧道失败：$(cat "$LOGS/t4.log")"
# 目标不存在：两次真实连接失败后必须被判成 down（并快速拒绝），健康隧道不能被误杀
create_tunnel sni-a dead tcp "127.0.0.1:$PORT_NOBODY" "$PORT_DEAD" >"$LOGS/t5.log" 2>&1 \
  || die "新增 dead 隧道失败"

# sni + ACL：复审 R1 的回归。接入决策若还留在 tcp accept 循环里，这条隧道会照单全收。
create_tunnel sni-a sni-guarded sni "127.0.0.1:$PORT_ECHO" "$PORT_SNI_GUARD" \
  '"sni_host":"guarded.example.com","allow_cidrs":"10.0.0.0/8"' >"$LOGS/t6.log" 2>&1 \
  || die "新增带 ACL 的 sni 隧道失败：$(cat "$LOGS/t6.log")"

# udp / udp + ACL：复审 R2 的回归
create_tunnel sni-a udp-plain udp "127.0.0.1:$PORT_UDP_ECHO" "$PORT_UDP" >"$LOGS/t7.log" 2>&1 \
  || die "新增 udp 隧道失败：$(cat "$LOGS/t7.log")"
create_tunnel sni-a udp-guarded udp "127.0.0.1:$PORT_UDP_ECHO" "$PORT_UDP_GUARD" \
  '"allow_cidrs":"10.0.0.0/8"' >"$LOGS/t8.log" 2>&1 || die "新增带 ACL 的 udp 隧道失败"

# 明确拒绝「配了不会生效」的写法：udp 限速、通配符 sni_host（复审 R3 / R8）
out=$(create_tunnel sni-a udp-rate udp "127.0.0.1:$PORT_UDP_ECHO" 10017 '"rate_kbps":64')
case "$out" in
  *'"code"'*) : ;;
  *) die "udp 隧道限速本应被拒绝（当前数据面不支持）：$out" ;;
esac
ok "udp 隧道设置限速被明确拒绝，而不是静默无效"
out=$(create_tunnel sni-a wild sni "127.0.0.1:$PORT_ECHO" "$PORT_SNI_GUARD" \
  '"sni_host":"*.example.com"')
case "$out" in
  *'"code"'*) : ;;
  *) die "通配符 sni_host 本应被拒绝（永不匹配）：$out" ;;
esac
ok "通配符 sni_host 被拒绝，不会建出一条永不匹配的隧道"

step "启动客户端"
"$FRLC" "${CLIENT_ARGS[@]}" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(body "http://127.0.0.1:$PORT_ADMIN/metrics")
  # 两个条件都要：隧道监听在「会话注册」之前就已经 running，只等 running 会抢跑，
  # 随后 SNI 分流以「客户端不在线」拒掉连接，计数断言必挂（CI 上实测 4ms 的窗口）
  # 在线数按客户端去重：同一客户端会并行持有 tcp 族与 udp 族两条会话，等「会话 = 1」会永久不满足
  ready=0
  case "$metrics" in
    *'frl_clients_online 1'*) ready=$((ready + 1)) ;;
  esac
  case "$metrics" in
    *'frl_tunnels_running 8'*) ready=$((ready + 1)) ;;
  esac
  if [ "$ready" -eq 2 ]; then break; fi
  [ "$SECONDS" -lt "$deadline" ] || die "客户端或 8 条隧道未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "客户端上线，8 条隧道 running（含 3 条 sni、2 条 udp）"
wait_client_tunnels "$LOGS/client.log" 8 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"

# 后续 SNI 断言靠它发 ClientHello：缺了会表现为「计数一直是 0」，先给个明确报错
command -v openssl >/dev/null 2>&1 || die "缺少 openssl（sni 分流验收要用它发 ClientHello）"

metric() { body "http://127.0.0.1:$PORT_ADMIN/metrics" | grep -F "$1" | head -1; }
total_of() { metric "frl_tunnel_total{tunnel=\"$1\"" | awk '{print $2}'; }

step "SNI 分流：alpha / beta 各自的计数"
# 只发 ClientHello 就走：对端是 echo 而非 TLS，握手必然失败，但分流已经发生
openssl s_client -connect "127.0.0.1:$PORT_SNI" -servername alpha.example.com -quiet </dev/null >/dev/null 2>&1 || true
sleep 0.4
[ "$(total_of 1)" = "1" ] || die "alpha 隧道计数应为 1，实际 $(total_of 1)"
[ "$(total_of 2)" = "0" ] || die "beta 隧道不应被计数，实际 $(total_of 2)"
ok "alpha.example.com → 隧道 1"

openssl s_client -connect "127.0.0.1:$PORT_SNI" -servername beta.example.com -quiet </dev/null >/dev/null 2>&1 || true
sleep 0.4
[ "$(total_of 2)" = "1" ] || die "beta 隧道计数应为 1，实际 $(total_of 2)"
[ "$(total_of 1)" = "1" ] || die "alpha 计数不应变化，实际 $(total_of 1)"
ok "beta.example.com → 隧道 2"

step "未匹配的 server_name 不得落到任何隧道"
openssl s_client -connect "127.0.0.1:$PORT_SNI" -servername nobody.example.com -quiet </dev/null >/dev/null 2>&1 || true
# 不带 SNI 的裸 TCP 也不该命中
"$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_SNI" --bytes 4096 --conns 1 >/dev/null 2>&1 || true
sleep 0.4
[ "$(total_of 1)" = "1" ] && [ "$(total_of 2)" = "1" ] || die "无匹配流量污染了隧道计数"
ok "无匹配连接被丢弃（两条 sni 计数均未增长）"

step "隧道级 ACL：白名单不含本机时必须拒绝"
code=$("$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP2" --bytes 4096 --conns 1 >/dev/null 2>&1; echo $?)
[ "$code" -ne 0 ] || die "ACL 隧道本应拒绝 127.0.0.1"
ok "127.0.0.1 被 allow_cidrs=10.0.0.0/8 拒绝"

step "SNI 隧道同样执行 ACL（复审 R1 回归）"
openssl s_client -connect "127.0.0.1:$PORT_SNI_GUARD" -servername guarded.example.com -quiet </dev/null >/dev/null 2>&1 || true
sleep 0.6
[ "$(total_of 6)" = "0" ] || die "sni 隧道 ACL 未生效：计数 $(total_of 6) 说明已经建流转发"
ok "guarded.example.com 被 allow_cidrs 拒绝，未建流"

step "UDP 隧道同样执行 ACL（复审 R2 回归）"
"$FRL" --config frl.toml udp-bench --addr "127.0.0.1:$PORT_UDP_GUARD" --count 1 >/dev/null 2>&1 || true
sleep 0.6
[ "$(total_of 8)" = "0" ] || die "udp 隧道 ACL 未生效：已建会话 $(total_of 8) 条"
ok "来自 127.0.0.1 的 UDP 包被丢弃，未建会话"

step "回归：不带 ACL 的 UDP 隧道仍可用（ACL 未误伤）"
"$FRL" --config frl.toml udp-bench --addr "127.0.0.1:$PORT_UDP" --count 20 --size 256 \
  >"$LOGS/udp.log" 2>&1 || die "普通 UDP 隧道转发失败：$(tail -n 5 "$LOGS/udp.log")"
grep -q '丢失 0 包' "$LOGS/udp.log" || die "UDP 回包有丢失"
ok "$(grep '完成：' "$LOGS/udp.log" | tail -1)"

step "回归：普通 tcp 隧道仍可用（ACL 未误伤）"
"$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP" --bytes 262144 --conns 2 >"$LOGS/bench.log" 2>&1 \
  || die "普通隧道转发失败：$(tail -n 10 "$LOGS/bench.log")"
grep -q '校验一致' "$LOGS/bench.log" || die "字节校验不一致"
ok "$(grep '完成：' "$LOGS/bench.log" | tail -1)"

step "健康检查（被动上报）：有成功连接→up，连续失败→down，零流量→unknown"
# 服务端不再合成探测：健康只来自客户端的真实数据连接。隧道 1 已经过上面的
# openssl 尝试（客户端成功连上 echo），所以应当是 up 而不是 unknown。
deadline=$((SECONDS + 15))
until [ "$(metric 'frl_tunnel_healthy{tunnel="1"' | awk '{print $2}')" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "有成功连接的隧道应为 health=1，实际：$(metric 'frl_tunnel_healthy{tunnel="1"' || true)"
  sleep 0.5
done
ok "隧道 1（有真实成功连接）health=1"

# 死目标：连两次都失败（端口无人监听）→ 客户端连续失败判定 down 并补发上报
for _ in 1 2; do
  "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_DEAD" --bytes 4096 --conns 1 \
    >/dev/null 2>&1 || true
  sleep 0.3
done
deadline=$((SECONDS + 15))
until [ "$(metric 'frl_tunnel_healthy{tunnel="5"' | awk '{print $2}')" = "0" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "死目标未被判 down，实际：$(metric 'frl_tunnel_healthy{tunnel="5"' || true)"
  sleep 0.5
done
ok "隧道 5（连续两次真实连接失败）health=0"

# 零流量隧道没有证据，必须保持 unknown：指标里根本不输出这一行，而不是假装 up
[ -z "$(metric 'frl_tunnel_healthy{tunnel="6"' || true)" ] \
  || die "零流量隧道不应有健康结论，实际：$(metric 'frl_tunnel_healthy{tunnel="6"')"
ok "零流量隧道保持 unknown（/metrics 不输出）"

"$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TCP" --bytes 65536 --conns 1 >"$LOGS/bench2.log" 2>&1 \
  || die "健康判定期间正常隧道反而不可用：$(tail -n 5 "$LOGS/bench2.log")"
grep -q '校验一致' "$LOGS/bench2.log" || die "健康判定期间字节校验失败"
ok "健康判定期间正常隧道仍可转发"

echo
echo "SNI / ACL / 健康检查（被动）端到端通过"
