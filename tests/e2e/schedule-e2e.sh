#!/usr/bin/env bash
# 端到端：隧道定时开关（17 册 §10）——真实服务端 + 客户端 + cron 触发。
#
# 断言：
#   1. 秒级规则 `*/10 * * * * *` 到点执行 off：隧道 enabled=false、state=stopped，
#      客户端本地隧道表收敛到 0 条；
#   2. 再加 on 规则：到点启用 → enabled=true、state=running，`bench` 字节校验一致；
#   3. 人工禁用后被下一次 on 规则覆盖回启用；审计出现 `scheduler:<id>` 的 `tunnel.schedule`；
#   4. 全局暂停：到期规则只滚动 next_run_at 不执行（人工禁用后跨过一个周期仍保持停用）；
#      恢复后错过的执行不补（立即仍停用、next_run_at 不变），下一个正常到点照常触发；
#   5. 重启服务端且保留到期规则：启动后不执行该规则，next_run_at 重算到未来；
#   6. `frl schedule` CLI 增删改查 / 立即执行 / 暂停恢复走同一份 store 校验（审计 actor=cli）；
#   7. 删除隧道后规则级联消失；`frl config export` 不含规则（17 册拍板 D4）。
#
# 用法：
#   tests/e2e/schedule-e2e.sh
#   KEEP=1 tests/e2e/schedule-e2e.sh      # 保留现场
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18088}
PORT_AP=${PORT_AP:-18038}
PORT_TUNNEL=${PORT_TUNNEL:-10040}
PORT_ECHO=${PORT_ECHO:-19040}
BYTES=${BYTES:-262144}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/schedule-run-$$"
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

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"

[log]
level = "info"
EOF

"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_AP" >"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败：$(cat "$LOGS/endpoint.log")"
. "$ROOT/tests/e2e/lib/admin.sh"
metric() { v1_body "$ADMIN_BASE/v1/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }
API_TOKEN=$(create_api_token e2e-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"

start_server() {
  "$FRL" --config frl.toml server >"$LOGS/server-$1.log" 2>&1 &
  SERVER_PID=$!
  PIDS+=($SERVER_PID)
  local deadline=$((SECONDS + WAIT_SECS))
  until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
    [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server-$1.log")"
    sleep 0.3
  done
}

stop_server() {
  kill "$SERVER_PID" 2>/dev/null || true
  local deadline=$((SECONDS + 15))
  while kill -0 "$SERVER_PID" 2>/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || { kill -9 "$SERVER_PID" 2>/dev/null || true; break; }
    sleep 0.1
  done
  wait "$SERVER_PID" 2>/dev/null || true
}

# 隧道字段（列表里只有这一条普通隧道；`enabled` / `state` 取第一处即本隧道的值）
tunnel_field() {
  api GET /api/tunnels | grep -o "\"$1\":[^,}]*" | head -n 1 | cut -d: -f2- | tr -d '"'
}

# 等隧道 enabled 达到期望（超时打印当前隧道 JSON）
wait_enabled() {
  local want=$1 timeout=$2 got
  local deadline=$((SECONDS + timeout))
  while :; do
    got=$(tunnel_field enabled)
    [ "$got" = "$want" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || die "隧道 enabled 未在 ${timeout}s 内变成 $want（当前 $got）：$(api GET /api/tunnels)"
    sleep 0.3
  done
}

# 等客户端日志最后一条「本地隧道表已更新 tunnels=N」的条数恰好等于期望
wait_client_tunnels_exact() {
  local log=$1 want=$2 deadline=$((SECONDS + WAIT_SECS)) n
  while :; do
    n=$(grep -o '本地隧道表已更新 tunnels=[0-9]*' "$log" 2>/dev/null | tail -n 1 | grep -o '[0-9]*$') || true
    [ -n "${n:-}" ] && [ "$n" = "$want" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || die "客户端隧道表未在 ${WAIT_SECS}s 内收敛到 $want 条（当前 ${n:-?}）：$(tail -n 10 "$log")"
    sleep 0.1
  done
}

# 规则 JSON 单项取字段：sched_field <note> <字段名>
sched_field() {
  local note=$1 field=$2 json item
  json=$(api GET "/api/tunnels/$TID/schedules")
  item=$(printf '%s' "$json" | grep -o "{[^{}]*\"note\":\"$note\"[^{}]*}" | head -n 1)
  [ -n "$item" ] || return 1
  printf '%s' "$item" | sed -n "s/.*\"$field\":\([^,}]*\).*/\1/p" | tr -d '"'
}

# 建规则（REST，管理面写操作会立刻唤醒调度器）
create_rule() { # action note cron -> 输出规则 id
  local action=$1 note=$2 cron=$3 out id
  out=$(api POST "/api/tunnels/$TID/schedules" \
    "{\"action\":\"$action\",\"cron\":\"$cron\",\"enabled\":true,\"note\":\"$note\"}")
  id=$(printf '%s' "$out" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || die "新建定时规则失败：$out"
  printf '%s' "$id"
}

# 停用规则（清空排期，避免不同步相的规则互相覆盖）
disable_rule() { # id
  local id=$1 out
  out=$(api PATCH "/api/schedules/$id" '{"enabled":false}')
  case "$out" in
    *'"enabled":false'*) : ;;
    *) die "停用规则 #$id 失败：$out" ;;
  esac
}

# 等规则 next_run_at 滚动成新值，结果写入全局 NEW_NEXT
wait_next_changed() { # note old
  local note=$1 old=$2 deadline=$((SECONDS + 25)) cur
  while :; do
    cur=$(sched_field "$note" next_run_at || true)
    if [ -n "$cur" ] && [ "$cur" != "$old" ]; then NEW_NEXT=$cur; return 0; fi
    [ "$SECONDS" -lt "$deadline" ] || die "规则 $note 的 next_run_at 未在 25s 内滚动（仍为 $old）"
    sleep 0.2
  done
}

# 设置某键并确认写入成功（PATCH /api/settings 成功返回 {"ok":true,...}）
patch_setting() { # json
  local out
  out=$(api PATCH /api/settings "$1")
  case "$out" in
    *'"ok":true'*) : ;;
    *) die "修改设置失败：$out" ;;
  esac
}

step "准备：启动服务端、客户端并让隧道 running"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
start_server 1
admin_login || die "管理面登录失败"
# 全局定时默认 0（暂停）：先打开开关
patch_setting '{"tunnel_schedule_enabled":"1"}'
INVITE=$(create_client e2e-s) || die "建客户端失败"
TUNNEL_JSON=$(create_tunnel e2e-s t1 tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL") || die "建隧道失败：$TUNNEL_JSON"
TID=$(printf '%s' "$TUNNEL_JSON" | sed -n 's/.*"id":\([0-9]*\).*/\1/p' | head -n 1)
[ -n "$TID" ] || die "未解析到隧道 id：$TUNNEL_JSON"
"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)
deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_clients_online)" = "1" ] && [ "$(tunnel_field state)" = "running" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "客户端或隧道未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client.log" 1 || die "客户端未应用隧道表"
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 1 >"$LOGS/bench-init.log" 2>&1 \
  || die "初始 bench 失败：$(tail -n 10 "$LOGS/bench-init.log")"
grep -q '校验一致' "$LOGS/bench-init.log" || die "初始 bench 字节校验不一致"
ok "客户端在线、隧道 #$TID running、初始转发校验一致"

step "1. off 规则到点：隧道停用且客户端隧道表清空"
SID_OFF=$(create_rule off e2e-off "*/10 * * * * *")
ok "已新增 off 规则 #$SID_OFF（*/10 * * * * *）"
wait_enabled false 25
wait_client_tunnels_exact "$LOGS/client.log" 0
disable_rule "$SID_OFF"
ok "规则 #$SID_OFF 到点执行：enabled=false、客户端隧道表 0 条（随后停用该规则避免干扰）"

step "2. on 规则到点：隧道恢复运行且转发校验一致"
SID_ON=$(create_rule on e2e-on "*/10 * * * * *")
ok "已新增 on 规则 #$SID_ON（*/10 * * * * *）"
wait_enabled true 25
wait_client_tunnels_exact "$LOGS/client.log" 1
deadline=$((SECONDS + WAIT_SECS))
until [ "$(tunnel_field state)" = "running" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "隧道未在 ${WAIT_SECS}s 内回到 running（当前 $(tunnel_field state)）"
  sleep 0.3
done
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 1 >"$LOGS/bench-on.log" 2>&1 \
  || die "恢复后 bench 失败：$(tail -n 10 "$LOGS/bench-on.log")"
grep -q '校验一致' "$LOGS/bench-on.log" || die "恢复后字节校验不一致"
ok "规则 #$SID_ON 到点执行：enabled=true、running、bench 校验一致"

step "3. 人工停用被下一次 on 规则覆盖；审计记 scheduler"
api PATCH "/api/tunnels/$TID" '{"enabled":false}' >"$LOGS/manual-off.log" \
  || die "人工停用失败：$(cat "$LOGS/manual-off.log")"
wait_enabled false 10
wait_client_tunnels_exact "$LOGS/client.log" 0
wait_enabled true 25
AUDIT=$(api GET "/api/audit?limit=200")
case "$AUDIT" in
  *'"actor":"scheduler:'*) : ;;
  *) die "审计中没有 scheduler 执行记录：$AUDIT" ;;
esac
case "$AUDIT" in
  *'"action":"tunnel.schedule"'*) : ;;
  *) die "审计中没有 tunnel.schedule 动作：$AUDIT" ;;
esac
ok "人工停用后由 #$SID_ON 重新启用；审计含 scheduler 的 tunnel.schedule"

step "4. 全局暂停：到期规则只滚动不执行；恢复后不补执行"
patch_setting '{"tunnel_schedule_enabled":"0"}'
BEFORE_NEXT=$(sched_field e2e-on next_run_at) || die "未找到 on 规则"
wait_next_changed e2e-on "$BEFORE_NEXT"
ok "暂停已生效：on 规则 next_run_at 已滚动（$BEFORE_NEXT → $NEW_NEXT）"
# 暂停期间人工停用，再跨过一个周期：隧道必须保持停用
api PATCH "/api/tunnels/$TID" '{"enabled":false}' >"$LOGS/paused-off.log" \
  || die "暂停期间人工停用失败：$(cat "$LOGS/paused-off.log")"
wait_enabled false 10
wait_client_tunnels_exact "$LOGS/client.log" 0
NEXT1=$(sched_field e2e-on next_run_at) || die "未找到 on 规则"
wait_next_changed e2e-on "$NEXT1"
[ "$(tunnel_field enabled)" = "false" ] || die "暂停期间 on 规则仍执行了（$(api GET /api/tunnels)）"
ok "暂停期间跨过一个周期：隧道保持 enabled=false"

RESUME_NEXT=$NEW_NEXT
patch_setting '{"tunnel_schedule_enabled":"1"}'
sleep 1.2
[ "$(tunnel_field enabled)" = "false" ] || die "恢复后立即补执行了暂停期间错过的规则（$(api GET /api/tunnels)）"
IMMEDIATE_NEXT=$(sched_field e2e-on next_run_at) || die "未找到 on 规则"
[ "$IMMEDIATE_NEXT" = "$RESUME_NEXT" ] || die "恢复后 next_run_at 被改动（$RESUME_NEXT → $IMMEDIATE_NEXT）"
ok "恢复后未补执行：立即仍停用，next_run_at 保持 $RESUME_NEXT"
# 下一个正常到点应照常触发（证明恢复真的生效）
wait_enabled true 25
wait_client_tunnels_exact "$LOGS/client.log" 1
ok "恢复后的下一个到点正常触发（enabled=true）"

step "5. 重启服务端且保留到期规则：启动后不执行、next_run_at 重算到未来"
# 先停用 on 规则，避免重启跳过时 on 抢先覆盖 off 的效果
disable_rule "$SID_ON"
# off 规则定在本分钟之后的一个整秒触发（cron 6 段：秒 分 时 日 月 周），
# 保证建好后到停机之间有充分余量、到期时服务端确实不在线
SEC_NOW=$(date +%S); SEC_NOW=$((10#$SEC_NOW))
TARGET_SEC=$(( (SEC_NOW + 8) % 60 ))
SID_RESTART=$(create_rule off restart-off "$TARGET_SEC * * * * *")
ok "已新增 off 规则 #$SID_RESTART（秒 $TARGET_SEC 触发），准备停机"
stop_server
sleep 10 # 跨过 $TARGET_SEC，让 restart-off 规则在停机期间到期
start_server 2
admin_login || die "重启后管理面登录失败"
NOW_AFTER=$(($(date +%s) * 1000))
[ "$(tunnel_field enabled)" = "true" ] || die "重启后到期规则被补执行（$(api GET /api/tunnels)）"
OFF_NEXT=$(sched_field restart-off next_run_at) || die "重启后未找到 restart-off 规则"
[ -n "$OFF_NEXT" ] && [ "$OFF_NEXT" -gt "$NOW_AFTER" ] \
  || die "重启后 restart-off 规则 next_run_at 未重算到未来（$OFF_NEXT ≤ $NOW_AFTER）"
disable_rule "$SID_RESTART"
ok "停机期间到期的 off 规则未执行；next_run_at 已重算到未来（$OFF_NEXT）"

step "6. CLI：增删改查 / run / 暂停恢复（actor=cli，同一份 store 校验）"
CLI_ADD=$("$FRL" --config frl.toml schedule add --tunnel e2e-s/t1 --cron "0 3 * * *" \
  --action on --note cli-temp --disabled 2>&1) || die "CLI schedule add 失败：$CLI_ADD"
CLI_ID=$(printf '%s' "$CLI_ADD" | sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' | head -n 1)
[ -n "$CLI_ID" ] || die "未从 CLI 输出解析到规则 id：$CLI_ADD"
"$FRL" --config frl.toml schedule list --tunnel e2e-s/t1 >"$LOGS/sched-list.log" 2>&1 \
  || die "CLI schedule list 失败：$(cat "$LOGS/sched-list.log")"
grep -q 'cli-temp' "$LOGS/sched-list.log" || die "CLI 列表未出现新规则：$(cat "$LOGS/sched-list.log")"
"$FRL" --config frl.toml schedule set "$CLI_ID" --note cli-updated --enable >"$LOGS/sched-set.log" 2>&1 \
  || die "CLI schedule set 失败：$(cat "$LOGS/sched-set.log")"
grep -q '已更新定时规则' "$LOGS/sched-set.log" || die "CLI set 输出异常：$(cat "$LOGS/sched-set.log")"
"$FRL" --config frl.toml schedule run "$CLI_ID" >"$LOGS/sched-run.log" 2>&1 \
  || die "CLI schedule run 失败：$(cat "$LOGS/sched-run.log")"
AUDIT=$(api GET "/api/audit?limit=200")
case "$AUDIT" in
  *'"actor":"cli"'*) : ;;
  *) die "审计中没有 CLI 操作记录：$AUDIT" ;;
esac
case "$AUDIT" in
  *'"action":"schedule.run"'*) : ;;
  *) die "审计中没有 schedule.run：$AUDIT" ;;
esac
"$FRL" --config frl.toml schedule rm "$CLI_ID" >"$LOGS/sched-rm.log" 2>&1 \
  || die "CLI schedule rm 失败：$(cat "$LOGS/sched-rm.log")"
"$FRL" --config frl.toml schedule list >"$LOGS/sched-list2.log" 2>&1 \
  || die "CLI schedule list 失败：$(cat "$LOGS/sched-list2.log")"
if grep -q 'cli-updated' "$LOGS/sched-list2.log"; then
  die "CLI 删除后规则仍在：$(cat "$LOGS/sched-list2.log")"
fi
# 重复新增必须被同一份 store 校验拒绝（唯一键冲突）
if "$FRL" --config frl.toml schedule add --tunnel e2e-s/t1 --cron "*/10 * * * * *" \
  --action on --note dup >"$LOGS/sched-dup.log" 2>&1; then
  die "重复新增同 (cron, action) 规则竟然成功"
fi
"$FRL" --config frl.toml schedule pause >"$LOGS/sched-pause.log" 2>&1 || die "CLI schedule pause 失败"
"$FRL" --config frl.toml setting list >"$LOGS/setting-paused.log" 2>&1 || die "CLI setting list 失败"
grep -q 'tunnel_schedule_enabled = 0' "$LOGS/setting-paused.log" \
  || die "CLI pause 未写入 tunnel_schedule_enabled=0：$(cat "$LOGS/setting-paused.log")"
"$FRL" --config frl.toml schedule resume >"$LOGS/sched-resume.log" 2>&1 || die "CLI schedule resume 失败"
"$FRL" --config frl.toml setting list >"$LOGS/setting-resumed.log" 2>&1 || die "CLI setting list 失败"
grep -q 'tunnel_schedule_enabled = 1' "$LOGS/setting-resumed.log" \
  || die "CLI resume 未写入 tunnel_schedule_enabled=1：$(cat "$LOGS/setting-resumed.log")"
ok "CLI 增 / 列 / 改 / 立即执行 / 删 / 暂停恢复 均通过（审计 actor=cli）"

step "7. 删除隧道级联清空规则；config export 不含规则（拍板 D4）"
DEL=$(api DELETE "/api/tunnels/$TID")
[ -n "$DEL" ] || die "删除隧道无响应"
SCHED_AFTER=$(api GET "/api/tunnels/$TID/schedules")
case "$SCHED_AFTER" in
  *'隧道不存在'*|*'404'*|*'"items":[]'*) : ;;
  *) die "删除隧道后规则未级联清空：$SCHED_AFTER" ;;
esac
"$FRL" --config frl.toml schedule list >"$LOGS/sched-list3.log" 2>&1 \
  || die "CLI schedule list 失败：$(cat "$LOGS/sched-list3.log")"
grep -q '暂无定时规则' "$LOGS/sched-list3.log" || die "隧道删除后仍有规则：$(cat "$LOGS/sched-list3.log")"
"$FRL" --config frl.toml config export --out "$RUN/cfg.json" >"$LOGS/export.log" 2>&1 \
  || die "config export 失败：$(tail -n 10 "$LOGS/export.log")"
if grep -q 'e2e-on\|tunnel_schedules' "$RUN/cfg.json"; then
  die "config export 不应包含定时规则（拍板 D4）"
fi
ok "规则随隧道级联删除；config export 不含规则"

step "通过（定时开关端到端：规则触发 / 人工覆盖 / 暂停恢复 / 重启跳过 / CLI / 级联）"
