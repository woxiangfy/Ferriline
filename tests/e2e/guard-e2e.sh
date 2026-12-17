#!/usr/bin/env bash
# 端到端：三类「防护闸门」是否真的生效——每方向限速、fail2ban、单客户端策略。
#
# 断言：
#   1. 隧道 rate_kbps 生效：同样 1 MiB，限速隧道耗时明显更久（≥ 2s），
#      不限速隧道快得多；`frl_bytes_in_total` / `frl_bytes_out_total` 增量 ≥ 发送字节数。
#   2. fail2ban：fail_threshold=1 时错 token 首次失败即封禁；封禁期内**正确**客户端也连不上
#      （TCP 族与 QUIC 接入前一律被拒，在线客户端数保持 0，blocked_conns_total 增长）；
#      封禁到期后正确客户端恢复上线。
#   3. 单客户端策略 allowed_kinds=["udp"]：再建 tcp 隧道被 422 拒绝；已存在的 tcp 隧道
#      数据流被客户端按策略拒绝；新建 udp 隧道并 `udp-bench` 通过。
#   4. 隧道级并发上限 max_conns=1：占住唯一名额后，第二条连接被立刻拒绝，
#      并在该隧道统计里留下 `dropped_by_reason.tunnel_limit`（不静默）。
#   5. 拒绝连接入表：全局开关打开 + 隧道 deny 命中来源 → 窗口内连 5 次只落 **1 行**
#      `stage=denied` 记录，写清命中的 CIDR、字节 0、client_id 非 0；且
#      `stage=conn&errors=false` 的视图里不含它（过滤下推生效）。
#
# 用法：
#   tests/e2e/guard-e2e.sh
#   KEEP=1 tests/e2e/guard-e2e.sh      # 保留现场
#
# 端口约定（AGENTS.md 4.3）：管理面 18xxx、接入点 18xxx、公网端口 100xx、内网目标 19xxx。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18085}
PORT_AP=${PORT_AP:-18035}
PORT_T_RATE=${PORT_T_RATE:-10035}
PORT_T_FAST=${PORT_T_FAST:-10036}
PORT_T_POLICY_TCP=${PORT_T_POLICY_TCP:-10037}
PORT_T_POLICY_UDP=${PORT_T_POLICY_UDP:-10038}
PORT_T_LIMIT=${PORT_T_LIMIT:-10039}
PORT_T_DENY=${PORT_T_DENY:-10040}
PORT_ECHO=${PORT_ECHO:-19035}
PORT_ECHO_UDP=${PORT_ECHO_UDP:-19036}
BYTES=${BYTES:-1048576}
RATE_KBPS=${RATE_KBPS:-256}
# 限速下界：1 MiB / 256 KiB/s 约 3s（首秒有 1 个桶容量的突发），留 2s 余量
MIN_SECS=${MIN_SECS:-2.0}
WAIT_SECS=${WAIT_SECS:-30}
# 会话回收窗口：强杀客户端时 quic 族没有 CONNECTION_CLOSE，只能等空闲超时（20s；
# Windows 上实测约 28s），单独给一个更宽的窗口，别和「多久上线」混用同一个数
TEARDOWN_SECS=${TEARDOWN_SECS:-45}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/guard-run-$$"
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
hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$1" 2>/dev/null || true; }
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }
metric() { v1_body "$ADMIN_BASE/v1/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }
# bench 输出「完成：… 耗时 3.02s …」，取秒数
secs_of() { sed -n 's/.*耗时 \([0-9.]*\)s.*/\1/p' "$1" | tail -n 1; }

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

step "准备：接入点 127.0.0.1:$PORT_AP（tcp 族 + udp 族同端口）"
# 默认方式已是 wss / httpupgrade / quic 的并集；只把监听地址挪到测试端口
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_AP" >"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败：$(cat "$LOGS/endpoint.log")"
ok "endpoint listen=127.0.0.1:$PORT_AP"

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
until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

admin_login || die "管理面登录失败"
INVITE=$(create_client e2e-g) || die "建客户端失败"
TOKEN=$(invite_field t "$INVITE")
PIN=$(invite_field pin "$INVITE")
BRIDGE_PATH=$(invite_field p "$INVITE")
[ -n "$TOKEN" ] && [ -n "$PIN" ] && [ -n "$BRIDGE_PATH" ] || die "接入码解字段失败"
ok "客户端 e2e-g 已登记"

create_tunnel e2e-g t-rate tcp "127.0.0.1:$PORT_ECHO" "$PORT_T_RATE" "\"rate_kbps\":$RATE_KBPS" \
  >"$LOGS/t-rate.log" 2>&1 || die "建限速隧道失败：$(cat "$LOGS/t-rate.log")"
create_tunnel e2e-g t-fast tcp "127.0.0.1:$PORT_ECHO" "$PORT_T_FAST" >"$LOGS/t-fast.log" 2>&1 \
  || die "建不限速隧道失败：$(cat "$LOGS/t-fast.log")"
ok "隧道 t-rate（${RATE_KBPS} KB/s）与 t-fast（不限）已建"

step "启动客户端并等待隧道 running"
"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client.log" 2>&1 &
CLIENT_PID=$!
PIDS+=($CLIENT_PID)
deadline=$((SECONDS + WAIT_SECS))
while :; do
  metrics=$(v1_body "$ADMIN_BASE/v1/metrics")
  # 两个条件都要：隧道监听起来比「会话注册」更早，只等 running 会抢跑——
  # 紧跟着的 bench 会因「没有在线会话」被断开（CI 上表现为 Broken pipe）
  ready=0
  case "$metrics" in *"frl_clients_online 1"*) ready=$((ready + 1)) ;; esac
  case "$metrics" in *"frl_tunnels_running 2"*) ready=$((ready + 1)) ;; esac
  [ "$ready" -eq 2 ] && break
  [ "$SECONDS" -lt "$deadline" ] || die "客户端或两条隧道未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
ok "客户端上线，两条隧道 running"
wait_client_tunnels "$LOGS/client.log" 2 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"

step "限速：$BYTES 字节 × 1 连接，限速隧道必须慢于不限速隧道"
BEFORE=$(( $(metric frl_bytes_in_total) + 0 ))
"$FRL" bench --addr "127.0.0.1:$PORT_T_RATE" --bytes "$BYTES" --conns 1 >"$LOGS/bench-rate.log" 2>&1 \
  || die "限速隧道 bench 失败：$(tail -n 10 "$LOGS/bench-rate.log")"
grep -q '校验一致' "$LOGS/bench-rate.log" || die "限速隧道字节校验不一致"
SLOW=$(secs_of "$LOGS/bench-rate.log")
"$FRL" bench --addr "127.0.0.1:$PORT_T_FAST" --bytes "$BYTES" --conns 1 >"$LOGS/bench-fast.log" 2>&1 \
  || die "不限速隧道 bench 失败：$(tail -n 10 "$LOGS/bench-fast.log")"
grep -q '校验一致' "$LOGS/bench-fast.log" || die "不限速隧道字节校验不一致"
FAST=$(secs_of "$LOGS/bench-fast.log")
[ -n "$SLOW" ] && [ -n "$FAST" ] || die "未能从 bench 输出解析耗时"
awk -v slow="$SLOW" -v fast="$FAST" -v min="$MIN_SECS" \
  'BEGIN { if (!(slow >= min)) { printf "限速耗时 %.2fs 小于下界 %ss\n", slow, min; exit 1 }
           if (!(fast < slow)) { printf "不限速 %.2fs 未快于限速 %.2fs\n", fast, slow; exit 1 } }' \
  || die "限速断言失败"
ok "限速 ${SLOW}s / 不限速 ${FAST}s（下界 ${MIN_SECS}s）"

# 每方向各搬运 BYTES，进程级累计应至少各增 BYTES（限速隧道 + 不限速隧道两轮）
AFTER_IN=$(( $(metric frl_bytes_in_total) + 0 ))
AFTER_OUT=$(( $(metric frl_bytes_out_total) + 0 ))
[ $((AFTER_IN - BEFORE)) -ge $((BYTES * 2)) ] \
  || die "frl_bytes_in_total 增量不足：$BEFORE → $AFTER_IN（期望 ≥ $((BYTES * 2))）"
[ "$AFTER_OUT" -ge $((BYTES * 2)) ] || die "frl_bytes_out_total 异常：$AFTER_OUT"
ok "frl_bytes_in_total +$((AFTER_IN - BEFORE))、frl_bytes_out_total=$AFTER_OUT"

step "隧道级并发上限：max_conns=1 时第二条连接被拒并留下计数"
create_tunnel e2e-g t-limit tcp "127.0.0.1:$PORT_ECHO" "$PORT_T_LIMIT" '"max_conns":1' \
  >"$LOGS/t-limit.log" 2>&1 || die "建并发上限隧道失败：$(cat "$LOGS/t-limit.log")"
deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_tunnels_running)" = "3" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "并发上限隧道未在 ${WAIT_SECS}s 内 running（当前 $(metric frl_tunnels_running)）"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client.log" 3 || die "客户端未在 ${WAIT_SECS}s 内拿到第 3 条隧道"

# 占住唯一的名额：连接建立后服务端会为它开一条流，`active_streams` 随即变 1
( exec 3<>"/dev/tcp/127.0.0.1/$PORT_T_LIMIT"; sleep 3 ) 2>/dev/null &
HOLD_PID=$!
PIDS+=($HOLD_PID)
deadline=$((SECONDS + 10))
until case "$(api GET /api/tunnels)" in *'"active_streams":1'*) true ;; *) false ;; esac; do
  [ "$SECONDS" -lt "$deadline" ] || die "占用连接未在 10s 内计入 active_streams"
  sleep 0.2
done

# 第二条连接：TCP 层能连上（服务端先 accept 再决定），但读不到任何字节就被断开
( exec 4<>"/dev/tcp/127.0.0.1/$PORT_T_LIMIT" ) 2>/dev/null || true
deadline=$((SECONDS + 10))
until case "$(api GET /api/tunnels)" in *'"tunnel_limit"'*) true ;; *) false ;; esac; do
  [ "$SECONDS" -lt "$deadline" ] || die "超限连接没有被计数（dropped_by_reason 里没有 tunnel_limit）"
  sleep 0.2
done
ok "超限连接被拒并计入 dropped_by_reason.tunnel_limit"
kill "$HOLD_PID" 2>/dev/null || true

step "拒绝连接入表：deny 命中的连接落一行（60s 窗口内只落一行）"
# 全局开关先用管理面打开（PATCH 会 notify，隧道立刻重算生效值；CLI 只能等 15s 轮询），
# 再建一条「按来源拒绝自己」的隧道：来源规则是最容易确定性触发的拒绝。
ok_switch=$(api PATCH /api/settings '{"log_denied_connections":"1"}') \
  || die "打开 log_denied_connections 失败：$ok_switch"
case "$ok_switch" in
  *'"ok":true'*) : ;;
  *) die "打开 log_denied_connections 失败：$ok_switch" ;;
esac
DENY_JSON=$(create_tunnel e2e-g t-deny tcp "127.0.0.1:$PORT_ECHO" "$PORT_T_DENY" \
  '"deny_cidrs":"127.0.0.1/32"') || die "建拒绝入表隧道失败：$DENY_JSON"
DENY_ID=$(printf '%s' "$DENY_JSON" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
[ -n "$DENY_ID" ] || die "未解析到 t-deny 的 id：$DENY_JSON"
deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_tunnels_running)" = "4" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "拒绝入表隧道未在 ${WAIT_SECS}s 内 running（当前 $(metric frl_tunnels_running)）"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client.log" 4 || die "客户端未在 ${WAIT_SECS}s 内拿到第 4 条隧道"
ok "t-deny（deny 127.0.0.1/32，id=$DENY_ID）已 running"

# 同一来源在窗口内连 5 次：TCP 层能建立（服务端 accept 后才判规则），随即被断开
for _ in 1 2 3 4 5; do
  ( exec 6<>"/dev/tcp/127.0.0.1/$PORT_T_DENY" ) 2>/dev/null || true
done
# 记录走「有界通道 + 500ms 批量刷盘」，所以先等它落库（等到 1 条就停），再断言「恰好 1 条」：
# 直接查一次会撞上刷盘延迟，报「0 条」而不是真的有问题
# grep 的 `|| true` 不能省：pipefail 下无匹配会让整条管道返回 1，
# 赋值语句在 set -e 里直接退出（本段脚本此前从未运行过，第一次跑就踩在这里）
COUNT=0
deadline=$((SECONDS + 10))
while :; do
  DENIED=$(api GET "/api/logs/connections?stage=denied&tunnel_id=$DENY_ID&limit=50")
  COUNT=$(printf '%s' "$DENIED" | { grep -o '"stage":"denied"' || true; } | wc -l | tr -d ' ')
  [ "${COUNT:-0}" -ge 1 ] && break
  [ "$SECONDS" -lt "$deadline" ] || die "拒绝记录未在 10s 内落库：$DENIED"
  sleep 0.3
done
[ "$COUNT" = "1" ] || die "60s 窗口内应恰好 1 条拒绝记录，实际 $COUNT：$DENIED"
case "$DENIED" in
  *"127.0.0.1/32"*) : ;;
  *) die "拒绝记录没写命中哪条规则：$DENIED" ;;
esac
# 没进转发，字节恒 0（两个字段分开查，不假设 JSON 的键顺序）
printf '%s' "$DENIED" | grep -q '"bytes_in":0' || die "拒绝记录不该有入向字节：$DENIED"
printf '%s' "$DENIED" | grep -q '"bytes_out":0' || die "拒绝记录不该有出向字节：$DENIED"
RECORD_CLIENT=$(printf '%s' "$DENIED" | sed -n 's/.*"client_id":\([0-9]*\).*/\1/p' | head -n 1)
[ -n "$RECORD_CLIENT" ] && [ "$RECORD_CLIENT" != "0" ] \
  || die "拒绝记录必须带 client_id（否则日志页「客户端」列全是 0）：$DENIED"
ok "5 次连接只落 1 行：$(printf '%s' "$DENIED" | sed -n 's/.*"error":"\([^"]*\)".*/\1/p' | head -n 1)"

# 过滤下推的对照实验（缺了前一半，后一半是永真的）：
#   a) 不带 stage 过滤时这条记录必须在 —— 证明它确实躺在同一张表里；
#   b) 加上 stage=conn&errors=false 就看不到，且 items 为空 —— 证明过滤发生在 SQL。
# 早先这里用 `*"$DENY_ID"*` 判断，而 `DENY_ID` 是纯数字，任何含该数字的字段都会命中，
# 且 `tunnel_id` 已把它筛成空数组，断言永远通过、什么也没证明。
ALL_OF_TUNNEL=$(api GET "/api/logs/connections?tunnel_id=$DENY_ID&limit=50")
case "$ALL_OF_TUNNEL" in
  *'"stage":"denied"'*) : ;;
  *) die "不带 stage 过滤时应能看到这条拒绝记录：$ALL_OF_TUNNEL" ;;
esac
NORMAL=$(api GET "/api/logs/connections?stage=conn&errors=false&tunnel_id=$DENY_ID&limit=50")
case "$NORMAL" in
  *'"stage":"denied"'*) die "stage=conn 的视图里出现了拒绝记录：$NORMAL" ;;
esac
case "$NORMAL" in
  *'"items":[]'*) : ;;
  *) die "t-deny 没有正常连接，「正常」视图必须为空：$NORMAL" ;;
esac
ok "stage=conn&errors=false 只剩空 items（过滤已下推到 SQL）"

step "fail2ban：fail_threshold=1，错 token 首次即封禁"
# 正常客户端先下线，避免封禁期间它的重连干扰断言
kill "$CLIENT_PID" 2>/dev/null || true
wait "$CLIENT_PID" 2>/dev/null || true
# 同一客户端在 tcp 族与 udp 族各持一条会话（ADR-014）：tcp 侧立刻收尾，
# quic 侧收不到关闭帧，要等服务端空闲超时（20s，Windows 实测约 28s）才回收
deadline=$((SECONDS + TEARDOWN_SECS))
until [ "$(metric frl_sessions_online)" = "0" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "客户端下线后会话未在 ${TEARDOWN_SECS}s 内归零（当前 $(metric frl_sessions_online)）"
  sleep 0.3
done
sec=$(api PATCH /api/security '{"fail_threshold":1,"fail_window_secs":60,"block_secs":8}') \
  || die "设置 fail_threshold 失败：$sec"
case "$sec" in
  *'"fail_threshold":1'*) : ;;
  *) die "设置 fail_threshold 失败：$sec" ;;
esac
ok "策略已更新（fail_threshold=1，block_secs=8）"

# 合法 base64url 但不对应任何客户端，服务端会按「凭据无效」计数
# 前缀局部禁用 MSYS 的路径改写：`--path /ws/xxx` 会被 Git Bash 转成 Windows 路径（同 access-point-e2e.sh）
MSYS2_ARG_CONV_EXCL="*" "$FRLC" --token "AAAAAAAAAAAAAAAA" --carrier wss --pin "$PIN" --path "$BRIDGE_PATH" \
  --server "127.0.0.1:$PORT_AP" >"$LOGS/wrong.log" 2>&1 &
WRONG_PID=$!
PIDS+=($WRONG_PID)
deadline=$((SECONDS + 15))
until [ "$(metric frl_security_blocked_ips)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "错 token 未在 15s 内触发封禁：$(tail -n 20 "$LOGS/wrong.log")"
  sleep 0.3
done
kill "$WRONG_PID" 2>/dev/null || true
ok "封禁已生效（frl_security_blocked_ips=1）"

BLOCKED_BEFORE=$(( $(metric frl_security_blocked_conns_total) + 0 ))
"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client-blocked.log" 2>&1 &
BLOCKED_PID=$!
PIDS+=($BLOCKED_PID)
# 客户端会依次尝试 TCP 族（wss / httpupgrade）与 UDP 族（quic），两条路径都应留下封禁记录。
# 封禁在协商之前生效，所以这里断言的是「接入循环」而不是某个具体承载。
deadline=$((SECONDS + 25))
while :; do
  BLOCK_LINES=$(grep -c '处于封禁期' "$LOGS/server.log" || true)
  CARRIERS_SEEN=$(grep -o 'carrier=[^ ]*' "$LOGS/server.log" | sort -u | tr '\n' ' ')
  BLOCKED_AFTER=$(( $(metric frl_security_blocked_conns_total) + 0 ))
  if [ "${BLOCK_LINES:-0}" -ge 2 ] && [ "$BLOCKED_AFTER" -gt "$BLOCKED_BEFORE" ]; then
    case "$CARRIERS_SEEN" in *"carrier=quic"*) break ;; esac
  fi
  [ "$SECONDS" -lt "$deadline" ] || die "封禁拒绝未覆盖 TCP/QUIC 两条路径（记录 ${BLOCK_LINES:-0} 条，路径 $CARRIERS_SEEN）"
  sleep 0.5
done
[ "$(metric frl_clients_online)" = "0" ] || die "封禁期内正确客户端竟然上线"
ok "正确客户端在封禁期内被拒（blocked_conns +$((BLOCKED_AFTER - BLOCKED_BEFORE))，路径 $CARRIERS_SEEN）"

step "封禁到期后自动恢复"
deadline=$((SECONDS + 30))
until [ "$(metric frl_security_blocked_ips)" = "0" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "封禁未在 30s 内到期"
  sleep 0.5
done
deadline=$((SECONDS + 40))
# 在线客户端数按客户端去重：该客户端会同时拉起 tcp 族与 udp 族两条会话
until [ "$(metric frl_clients_online)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "封禁到期后客户端未在 40s 内恢复：$(tail -n 20 "$LOGS/client-blocked.log")"
  sleep 0.5
done
ok "封禁到期，客户端已重新上线"
kill "$BLOCKED_PID" 2>/dev/null || true
# 等旧会话真正下线（quic 侧要等空闲超时），否则下一步会把残留会话误判成「策略客户端已上线」
deadline=$((SECONDS + TEARDOWN_SECS))
until [ "$(metric frl_sessions_online)" = "0" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "旧会话未在 ${TEARDOWN_SECS}s 内下线（当前 $(metric frl_sessions_online)）"
  sleep 0.3
done

step "客户端策略：allowed_kinds=[udp]"
INVITE_P=$(create_client e2e-policy) || die "建策略客户端失败"
# 先建一条 tcp 隧道（此时策略尚未收紧），用来验证「已存在的隧道数据流也会被拒绝」
create_tunnel e2e-policy p-tcp tcp "127.0.0.1:$PORT_ECHO" "$PORT_T_POLICY_TCP" \
  >"$LOGS/p-tcp.log" 2>&1 || die "建策略 tcp 隧道失败：$(cat "$LOGS/p-tcp.log")"
# 管理面 JSON 的键按字母序输出（serde_json 未开 preserve_order），所以不能假设 `"id"` 紧跟 `"name"`：
# 先用 `tr` 把每个对象拆成一行，再在含目标名字的那行里取 id
POLICY_ID=$(api GET /api/clients | tr '{' '\n' | grep -F '"name":"e2e-policy"' \
  | sed -n 's/.*"id":\([0-9]*\).*/\1/p' | head -n 1)
[ -n "$POLICY_ID" ] || die "未解析到 e2e-policy 的 id"
applied=$(api PUT "/api/clients/$POLICY_ID/policy" '{"allowed_kinds":["udp"]}') \
  || die "写入客户端策略失败：$applied"
case "$applied" in
  *'"applied"'*) : ;;
  *) die "写入客户端策略失败：$applied" ;;
esac
ok "e2e-policy 策略已收紧为 udp（id=$POLICY_ID）"

# 新建 tcp 隧道在管理面就被拦（不依赖客户端在线）
code=$(curl -s -o "$LOGS/deny.json" -w '%{http_code}' -b "$JAR" -c "$JAR" -X POST \
  -H 'Content-Type: application/json' -H "X-CSRF-Token: $CSRF" \
  -d "{\"client_name\":\"e2e-policy\",\"name\":\"p-deny\",\"kind\":\"tcp\",\"target_host\":\"127.0.0.1\",\"target_port\":$PORT_ECHO,\"public_port\":$((PORT_T_POLICY_TCP + 10))}" \
  "$ADMIN_BASE/api/tunnels")
[ "$code" = "422" ] || die "策略下新建 tcp 隧道期望 422，实际 $code：$(cat "$LOGS/deny.json")"
case "$(cat "$LOGS/deny.json")" in
  *"不允许类型"*) : ;;
  *) die "422 文案未说明策略拒绝：$(cat "$LOGS/deny.json")" ;;
esac
ok "策略下新建 tcp 隧道 → 422（allowed_kinds 拦截）"

create_tunnel e2e-policy p-udp udp "127.0.0.1:$PORT_ECHO_UDP" "$PORT_T_POLICY_UDP" \
  >"$LOGS/p-udp.log" 2>&1 || die "策略下建 udp 隧道失败：$(cat "$LOGS/p-udp.log")"
ok "同一策略下新建 udp 隧道成功"

"$FRLC" --token "$INVITE_P" --server "127.0.0.1:$PORT_AP" >"$LOGS/client-policy.log" 2>&1 &
PIDS+=($!)
deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_clients_online)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "策略客户端未上线：$(tail -n 20 "$LOGS/client-policy.log")"
  sleep 0.3
done
ok "策略客户端已上线"
wait_client_tunnels "$LOGS/client-policy.log" 1 || die "策略客户端未应用隧道表"

step "已存在的 tcp 隧道：数据流被客户端拒绝"
if "$FRL" bench --addr "127.0.0.1:$PORT_T_POLICY_TCP" --bytes 65536 --conns 1 \
     >"$LOGS/bench-policy-tcp.log" 2>&1; then
  die "策略不允许 tcp，但 bench 却成功了：$(tail -n 5 "$LOGS/bench-policy-tcp.log")"
fi
ok "tcp 数据流被拒（bench 失败）"

step "udp 隧道：10 包 × 1 会话，序号与内容校验"
"$FRL" udp-bench --addr "127.0.0.1:$PORT_T_POLICY_UDP" --count 10 --sessions 1 \
  >"$LOGS/udp-bench.log" 2>&1 || die "udp-bench 失败：$(tail -n 10 "$LOGS/udp-bench.log")"
grep -q '丢失 0 包' "$LOGS/udp-bench.log" || die "UDP 有丢包：$(cat "$LOGS/udp-bench.log")"
ok "$(tail -n 1 "$LOGS/udp-bench.log")"

step "通过（限速 / fail2ban / 客户端策略，端口 $PORT_AP/$PORT_ADMIN）"
