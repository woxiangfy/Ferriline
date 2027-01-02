#!/usr/bin/env bash
# 命令通道（ADR-018 / 14-command-channel.md）端到端冒烟：
#   开关默认关 → 开启热生效 → 加密会话 + command.v1 就绪 → 下发 argv 直接 exec
#   → ok / failed / rejected（not_allowed / unknown_builtin）/ timeout / truncated 字节精确
#   → 并发 busy 409 → 策略禁止 → @restart 重启后重连 → @reboot 无权限 failed
#   → 会话断开在途置 lost → 客户端未开启回 rejected{disabled} → 非加密承载 no_secure_session
#   → 历史列表与审计落库。
#
# 用法：
#   tests/e2e/command-e2e.sh
#   KEEP=1 tests/e2e/command-e2e.sh      # 保留现场
#
# 端口约定（AGENTS.md 4.3）：管理面 18xxx、接入点 18xxx。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18092}
PORT_CARRIER=${PORT_CARRIER:-18450}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/command-run-$$"
RUN_NAME=$(basename "$RUN")
LOGS="$RUN/logs"
mkdir -p "$LOGS"

# Windows（Git Bash / MSYS）下 `@restart` 是「启动新进程后旧进程退出」，PID 会变，
# 需要按命令行里的运行目录定位新进程；Linux 上 `exec` 保留 PID，不走这些分支。
IS_WIN=0
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) IS_WIN=1 ;;
esac
win_find_pids() { # <进程名> <命令行子串> → Windows PID（每行一个）
  powershell.exe -NoProfile -Command "Get-CimInstance Win32_Process -Filter \"Name='$1'\" | Where-Object { \$_.CommandLine -like '*$2*' } | Select-Object -ExpandProperty ProcessId" 2>/dev/null | tr -d '\r'
}
win_kill_pid() { # <Windows PID>
  taskkill //F //PID "$1" >/dev/null 2>&1 || true
}

PIDS=()
WIN_PIDS=()
cleanup() {
  local code=$? pid wpid name p
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill "$pid" 2>/dev/null || true
  done
  for wpid in "${WIN_PIDS[@]:-}"; do
    [ -n "${wpid:-}" ] || continue
    win_kill_pid "$wpid"
  done
  sleep 0.5
  for pid in "${PIDS[@]:-}"; do
    [ -n "${pid:-}" ] || continue
    kill -9 "$pid" 2>/dev/null || true
  done
  for wpid in "${WIN_PIDS[@]:-}"; do
    [ -n "${wpid:-}" ] || continue
    win_kill_pid "$wpid"
  done
  if [ "$IS_WIN" = "1" ]; then
    # 兜底：@restart 新起的进程不在 bash 作业表里，按运行目录（命令行含 --config 绝对路径）清掉
    for name in frlc.exe frl.exe; do
      for p in $(win_find_pids "$name" "$RUN_NAME"); do
        win_kill_pid "$p"
      done
    done
  fi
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
metric() {
  v1_body "$ADMIN_BASE/v1/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'
}

cd "$RUN"
# 命令通道只允许加密会话；明文 ws 用来验证 no_secure_session，所以打开 allow_plaintext_token
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"

[security]
allow_plaintext_token = true

[log]
level = "info"
EOF

step "准备接入点（wss,ws）与服务端"
"$FRL" --config frl.toml endpoint methods 1 "wss,ws" >"$LOGS/endpoint.log" 2>&1 \
  || die "设置接入方式失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_CARRIER" >>"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败"
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建探针 API 令牌失败"
"$FRL" --config "$RUN/frl.toml" server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)
deadline=$((SECONDS + WAIT_SECS))
until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
admin_login || die "管理面登录失败"
PY=$(command -v python3 || command -v python || true)
[ -n "$PY" ] || die "需要 python3 解析管理面返回的 JSON"
ok "服务端就绪"

jget() { printf '%s' "$1" | "$PY" -c "import json,sys; d=json.load(sys.stdin); v=d.get('$2'); print('' if v is None else v)"; }
wait_online() {
  local expected=$1 deadline=$((SECONDS + WAIT_SECS)) n
  while :; do
    n=$(metric frl_clients_online)
    [ "${n:-}" = "$expected" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || die "在线客户端数未达 $expected（当前 ${n:-?}）"
    sleep 0.2
  done
}
wait_terminal() {
  local id=$1 deadline=$((SECONDS + WAIT_SECS)) json status
  while :; do
    json=$(api GET "/api/commands/$id")
    status=$(printf '%s' "$json" | "$PY" -c "import json,sys; print(json.load(sys.stdin).get('status',''))")
    case "$status" in
      ok|failed|rejected|timeout|lost) printf '%s' "$json"; return 0 ;;
    esac
    [ "$SECONDS" -lt "$deadline" ] || die "命令 #$id 未在 ${WAIT_SECS}s 内到终态（当前 $status）：$json"
    sleep 0.2
  done
}
submit_cmd() { # <client_id> <json> → command id
  local out id
  out=$(api POST "/api/clients/$1/commands" "$2")
  id=$(printf '%s' "$out" | "$PY" -c "import json,sys; print(json.load(sys.stdin).get('id',''))")
  [ -n "$id" ] || die "提交命令失败：$out"
  printf '%s' "$id"
}

step "建客户端并启动 frlc（[commands] enabled=true，allow=[sh,sleep]）"
CREATE=$(api POST /api/clients '{"name":"e2e-command"}')
INVITE=$(jget "$CREATE" invite)
ID=$(printf '%s' "$CREATE" | "$PY" -c "import json,sys; print(json.load(sys.stdin)['client']['id'])")
[ -n "$INVITE" ] && [ -n "$ID" ] || die "建客户端失败：$CREATE"
cat > frlc.toml <<EOF
[log]
level = "info"

[commands]
enabled = true
max_timeout_ms = 10000
allow = ["sh", "sleep"]

[[server]]
name = "e2e"
token = "$INVITE"
addresses = ["127.0.0.1:$PORT_CARRIER"]
EOF
"$FRLC" --config "$RUN/frlc.toml" >"$LOGS/client.log" 2>&1 &
CLIENT_PID=$!
PIDS+=($CLIENT_PID)
wait_online 1
wait_client_tunnels "$LOGS/client.log" 0 || die "客户端未完成配置同步"
ok "客户端在线且配置已同步（id=$ID）"

step "全局开关默认关：下发 422 server_disabled"
OUT=$(api POST "/api/clients/$ID/commands" '{"argv":["sh","-c","echo hi"]}')
printf '%s' "$OUT" | grep -q 'server_disabled' || die "默认关时应 422 server_disabled：$OUT"
ok "默认关闭被拒（server_disabled）"

step "开启全局开关（热生效）并检查就绪态"
api PATCH /api/settings '{"commands_enabled":"1"}' >/dev/null
LIST=$(api GET /api/clients)
printf '%s' "$LIST" | "$PY" -c "
import json,sys
for c in json.load(sys.stdin)['items']:
    if c['id'] == $ID:
        assert c['command_ready'] is True, c
        assert c['command_block_reason'] is None, c
" || die "客户端未就绪：$LIST"
ok "command_ready=true / command_block_reason=null"

step "ok：stdout / stderr / 退出码 / 字节数"
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","printf hello; printf err >&2"],"timeout_ms":5000}')
RES=$(wait_terminal "$CMD")
printf '%s' "$RES" | "$PY" -c "
import json,sys
d=json.load(sys.stdin)
assert d['status']=='ok', d
assert d['exit_code']==0, d
assert d['stdout']=='hello', d
assert d['stderr']=='err', d
assert d['stdout_bytes']==5 and d['stderr_bytes']==3, d
assert d['truncated'] is False and d['late'] is False, d
" || die "ok 命令结果不符：$RES"
ok "ok #$CMD：stdout=hello stderr=err exit=0"

step "failed：非零退出码"
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","exit 7"],"timeout_ms":5000}')
RES=$(wait_terminal "$CMD")
printf '%s' "$RES" | "$PY" -c "
import json,sys
d=json.load(sys.stdin)
assert d['status']=='failed', d
assert d['exit_code']==7, d
" || die "failed 结果不符：$RES"
ok "failed #$CMD：exit_code=7"

step "rejected：not_allowed / unknown_builtin / invalid_args"
CMD=$(submit_cmd "$ID" '{"argv":["cat","/etc/hostname"]}')
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" status)" = "rejected" ] && [ "$(jget "$RES" reason)" = "not_allowed" ] \
  || die "白名单外应 rejected not_allowed：$RES"
CMD=$(submit_cmd "$ID" '{"argv":["@nope"]}')
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" status)" = "rejected" ] && [ "$(jget "$RES" reason)" = "unknown_builtin" ] \
  || die "未知内置应 rejected unknown_builtin：$RES"
OUT=$(api POST "/api/clients/$ID/commands" '{"argv":[]}')
printf '%s' "$OUT" | grep -q 'argv' || die "空 argv 应 400：$OUT"
ok "not_allowed / unknown_builtin / 空 argv 400"

step "truncated：40 KB 输出保留头尾各 16 KiB，omitted_bytes 精确"
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","yes a | head -c 40000"],"timeout_ms":5000}')
RES=$(wait_terminal "$CMD")
printf '%s' "$RES" | "$PY" -c "
import json,sys
d=json.load(sys.stdin)
assert d['status']=='ok', d
assert d['stdout_bytes']==40000, d
assert d['truncated'] is True, d
assert d['omitted_bytes']==40000-32768, d
assert len(d['stdout']) <= 32768, len(d['stdout'])
" || die "截断结果不符：$RES"
ok "truncated #$CMD：stdout_bytes=40000 omitted_bytes=7232"

step "timeout：本地超时杀进程并带回已输出内容"
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","printf started; sleep 30"],"timeout_ms":500}')
RES=$(wait_terminal "$CMD")
printf '%s' "$RES" | "$PY" -c "
import json,sys
d=json.load(sys.stdin)
assert d['status']=='timeout', d
assert d['exit_code'] is None and d['signal'] is None and d['reason'] is None, d
assert 'started' in (d.get('stdout') or ''), d
" || die "超时结果不符：$RES"
ok "timeout #$CMD：保留已输出内容"

step "busy：同客户端并发下发 409"
FIRST=$(submit_cmd "$ID" '{"argv":["sh","-c","sleep 3"],"timeout_ms":10000}')
OUT=$(api POST "/api/clients/$ID/commands" '{"argv":["sh","-c","echo second"]}')
printf '%s' "$OUT" | grep -q 'busy' || die "并发下发应 409 busy：$OUT"
RES=$(wait_terminal "$FIRST")
[ "$(jget "$RES" status)" = "ok" ] || die "第一条命令应成功：$RES"
ok "并发被拒（busy），在途命令完成后恢复"

step "客户端策略：commands_disabled=true → 422 policy_disabled"
api PUT "/api/clients/$ID/policy" '{"commands_disabled":true}' >/dev/null
OUT=$(api POST "/api/clients/$ID/commands" '{"argv":["sh","-c","echo x"]}')
printf '%s' "$OUT" | grep -q 'policy_disabled' || die "策略禁止应 422 policy_disabled：$OUT"
api GET /api/clients | "$PY" -c "
import json,sys
for c in json.load(sys.stdin)['items']:
    if c['id'] == $ID:
        assert c['command_ready'] is False and c['command_block_reason'] == 'policy_disabled', c
" || die "策略禁止后就绪态不符"
api PUT "/api/clients/$ID/policy" '{}' >/dev/null
ok "策略禁止生效并恢复"

step "@restart：先回 ok，再重启自身重连"
CMD=$(submit_cmd "$ID" '{"argv":["@restart"]}')
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" status)" = "ok" ] || die "@restart 应先回 ok：$RES"
# 必须等「新会话」就绪：@restart 回 ok 时旧会话尚未被服务端收尾（Linux exec 仅几毫秒，
# 旧会话此刻仍 command_ready=true），此时下发会落到旧会话并随断开被置 lost。
OLD_SESSION=$(jget "$RES" session_id)
[ -n "$OLD_SESSION" ] || die "@restart 结果缺少 session_id：$RES"
deadline=$((SECONDS + WAIT_SECS))
until api GET /api/sessions | "$PY" -c "
import json,sys
items=json.load(sys.stdin)['items']
raise SystemExit(0 if any(s['client_id']==$ID and s['session_id']!=$OLD_SESSION for s in items) else 1)
"; do
  [ "$SECONDS" -lt "$deadline" ] || die "@restart 后客户端未建立新会话"
  sleep 0.2
done
until api GET /api/clients | "$PY" -c "
import json,sys
for c in json.load(sys.stdin)['items']:
    if c['id'] == $ID and c['command_ready'] is True:
        raise SystemExit(0)
raise SystemExit(1)
"; do
  [ "$SECONDS" -lt "$deadline" ] || die "@restart 后客户端未重连就绪"
  sleep 0.2
done
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","printf back"]}')
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" stdout)" = "back" ] || die "@restart 后命令执行异常：$RES"
if [ "$IS_WIN" = "1" ]; then
  # Windows 上 @restart 换了新 PID：按运行目录定位唯一的新 frlc，供后续模拟会话断开
  CLIENT_WIN_PID=""
  deadline=$((SECONDS + WAIT_SECS))
  while :; do
    mapfile -t _pids < <(win_find_pids frlc.exe "$RUN_NAME")
    if [ "${#_pids[@]}" -eq 1 ] && [ -n "${_pids[0]:-}" ]; then
      CLIENT_WIN_PID=${_pids[0]}
      break
    fi
    [ "$SECONDS" -lt "$deadline" ] || die "@restart 后未定位到唯一的新 frlc 进程：${_pids[*]:-}"
    sleep 0.3
  done
  WIN_PIDS+=("$CLIENT_WIN_PID")
fi
ok "@restart 后重连并可继续执行命令"

step "@reboot：非 root 环境回 failed{permission_denied}"
if [ "$IS_WIN" = "1" ]; then
  ok "Windows 开发环境跳过 @reboot 断言（避免触发真重启）"
elif [ "$(id -u)" != "0" ]; then
  CMD=$(submit_cmd "$ID" '{"argv":["@reboot"]}')
  RES=$(wait_terminal "$CMD")
  [ "$(jget "$RES" status)" = "failed" ] && [ "$(jget "$RES" reason)" = "permission_denied" ] \
    || die "@reboot 应 failed permission_denied：$RES"
  ok "@reboot 权限不足（permission_denied）"
else
  ok "当前为 root，跳过 @reboot 断言（避免真重启）"
fi

step "历史列表与审计"
HIST=$(api GET "/api/clients/$ID/commands?limit=100")
printf '%s' "$HIST" | "$PY" -c "
import json,sys
d=json.load(sys.stdin)
items=d['items']
statuses={i['status'] for i in items}
assert {'ok','failed','rejected','timeout'} <= statuses, statuses
assert all('stdout' not in i and 'stderr' not in i for i in items), '历史列表不应含输出文本'
" || die "历史列表不符：$HIST"
AUDIT=$(api GET "/api/audit?limit=100")
printf '%s' "$AUDIT" | grep -q 'client.command' || die "审计缺 client.command：$AUDIT"
printf '%s' "$AUDIT" | grep -q 'client.command_result' || die "审计缺 client.command_result：$AUDIT"
ok "历史元数据完整、审计含下发与终态"

step "会话断开：在途命令置 lost（不换会话补发）"
CMD=$(submit_cmd "$ID" '{"argv":["sh","-c","sleep 30"],"timeout_ms":10000}')
sleep 0.3
if [ "$IS_WIN" = "1" ]; then
  win_kill_pid "$CLIENT_WIN_PID"
else
  kill -9 "$CLIENT_PID" 2>/dev/null || true
fi
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" status)" = "lost" ] || die "会话断开应置 lost：$RES"
wait_online 0
ok "在途命令 #$CMD 终态 lost"

step "客户端未开启 [commands]：rejected{disabled}"
CREATE2=$(api POST /api/clients '{"name":"e2e-command-disabled"}')
INVITE2=$(jget "$CREATE2" invite)
ID2=$(printf '%s' "$CREATE2" | "$PY" -c "import json,sys; print(json.load(sys.stdin)['client']['id'])")
cat > frlc2.toml <<EOF
[log]
level = "info"

[commands]
enabled = false

[[server]]
name = "e2e2"
token = "$INVITE2"
addresses = ["127.0.0.1:$PORT_CARRIER"]
EOF
"$FRLC" --config "$RUN/frlc2.toml" >"$LOGS/client2.log" 2>&1 &
PIDS+=($!)
wait_online 1
CMD=$(submit_cmd "$ID2" '{"argv":["sh","-c","echo no"]}')
RES=$(wait_terminal "$CMD")
[ "$(jget "$RES" status)" = "rejected" ] && [ "$(jget "$RES" reason)" = "disabled" ] \
  || die "客户端未开启应 rejected disabled：$RES"
ok "rejected{disabled}"

step "非加密承载（ws）：no_secure_session"
CREATE3=$(api POST /api/clients '{"name":"e2e-command-ws"}')
INVITE3=$(jget "$CREATE3" invite)
ID3=$(printf '%s' "$CREATE3" | "$PY" -c "import json,sys; print(json.load(sys.stdin)['client']['id'])")
RAW_TOKEN=$(invite_field t "$INVITE3")
PIN=$(invite_field pin "$INVITE3")
BRIDGE_PATH=$(invite_field p "$INVITE3")
[ -n "$RAW_TOKEN" ] && [ -n "$PIN" ] && [ -n "$BRIDGE_PATH" ] || die "接入码解字段失败"
cat > frlc3.toml <<EOF
[log]
level = "info"

[commands]
enabled = true

[[server]]
name = "e2e3"
token = "$RAW_TOKEN"
addresses = ["127.0.0.1:$PORT_CARRIER"]
pin = "$PIN"
carrier = "ws"
path = "$BRIDGE_PATH"
EOF
"$FRLC" --config "$RUN/frlc3.toml" >"$LOGS/client3.log" 2>&1 &
PIDS+=($!)
wait_online 2
api GET /api/clients | "$PY" -c "
import json,sys
for c in json.load(sys.stdin)['items']:
    if c['id'] == $ID3:
        assert c['command_ready'] is False and c['command_block_reason'] == 'no_secure_session', c
" || die "ws 会话就绪态不符：$(api GET /api/clients)"
OUT=$(api POST "/api/clients/$ID3/commands" '{"argv":["sh","-c","echo x"]}')
printf '%s' "$OUT" | grep -q 'no_secure_session' || die "ws 应 422 no_secure_session：$OUT"
ok "非加密承载不可下发（no_secure_session）"

echo
echo "全部通过：命令通道开关 / 就绪态 / 执行终态 / 截断 / 超时 / 策略 / 内置 / 会话断开 / 审计"
