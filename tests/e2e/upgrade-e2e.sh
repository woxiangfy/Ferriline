#!/usr/bin/env bash
# 端到端：版本级升级演练（P0-2）——旧 schema 库 → 当前二进制自动迁移 → 数据 / 接入码 / 隧道全在
#
# 场景（旧版本以「迁移执行到 0005 的库」模拟：0.1.14 对应 0005 schema；其后 0006 新增
# api_tokens、0007 新增 command_logs；本轮不要求旧二进制在场，避免脚本依赖历史产物）：
#   1. 当前二进制建库（客户端、接入码、TCP 隧道、服务器设置、停用定时规则）并验证转发；
#   2. 停服后把库退回 0005（删 api_tokens / command_logs 表与 0006 / 0007 的迁移记录）——
#      等价于 0.1.14 发布库；
#   3. 当前二进制启动：自动执行 0006 与 0007（不提示旧库、不要求重建），客户端 / 隧道 / 设置 /
#      定时规则原样保留，原接入码重新接入后 `bench` 字节校验一致，API 令牌可新建、命令历史可读写；
#   4. 库里出现未来版本的迁移记录（9999）时，启动/打开库必须被 `reject_legacy_schema`
#      拒绝并给出可达版本信息，不能半路迁坏库。
#
# 用法：
#   tests/e2e/upgrade-e2e.sh
#   KEEP=1 tests/e2e/upgrade-e2e.sh      # 保留现场
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18089}
PORT_AP=${PORT_AP:-18039}
PORT_TUNNEL=${PORT_TUNNEL:-10041}
PORT_ECHO=${PORT_ECHO:-19041}
BYTES=${BYTES:-1048576}
WAIT_SECS=${WAIT_SECS:-30}

PY=$(command -v python3 || command -v python || true)
[ -n "$PY" ] || { echo "需要 python3（用于模拟旧 schema 库）" >&2; exit 2; }

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/upgrade-run-$$"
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
      echo "== $(basename "$f")（末 25 行）" >&2
      tail -n 25 "$f" >&2 || true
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

start_server() { # log-suffix
  "$FRL" --config frl.toml server >"$LOGS/server-$1.log" 2>&1 &
  SERVER_PID=$!
  PIDS+=($SERVER_PID)
  # 就绪判定不用 /v1（升级后重建令牌表，旧令牌不存在）：直接等管理面可登录
  local deadline=$((SECONDS + WAIT_SECS))
  until admin_login 2>/dev/null; do
    kill -0 "$SERVER_PID" 2>/dev/null \
      || die "服务端启动即退出（$1）：$(tail -n 20 "$LOGS/server-$1.log")"
    [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server-$1.log")"
    sleep 0.3
  done
}

stop_pid() { # pid
  local pid=$1 deadline=$((SECONDS + 15))
  kill "$pid" 2>/dev/null || true
  while kill -0 "$pid" 2>/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || { kill -9 "$pid" 2>/dev/null || true; break; }
    sleep 0.1
  done
  wait "$pid" 2>/dev/null || true
}

tunnel_field() {
  api GET /api/tunnels | grep -o "\"$1\":[^,}]*" | head -n 1 | cut -d: -f2- | tr -d '"'
}

wait_tunnel_running() {
  local deadline=$((SECONDS + WAIT_SECS))
  while :; do
    [ "$(tunnel_field state)" = "running" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || die "隧道未在 ${WAIT_SECS}s 内 running（当前 $(tunnel_field state)）：$(api GET /api/tunnels)"
    sleep 0.3
  done
}

run_bench() { # tag
  "$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 2 >"$LOGS/bench-$1.log" 2>&1 \
    || die "bench（$1）失败：$(tail -n 10 "$LOGS/bench-$1.log")"
  grep -q '校验一致' "$LOGS/bench-$1.log" || die "bench（$1）字节校验不一致"
}

step "1. 当前二进制建库：客户端 / 接入码 / 隧道 / 设置 / 定时规则并验证转发"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
start_server 1
INVITE=$(create_client upgrade-c) || die "建客户端失败"
TUNNEL_JSON=$(create_tunnel upgrade-c t1 tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL") \
  || die "建隧道失败：$TUNNEL_JSON"
TID=$(printf '%s' "$TUNNEL_JSON" | sed -n 's/.*"id":\([0-9]*\).*/\1/p' | head -n 1)
[ -n "$TID" ] || die "未解析到隧道 id：$TUNNEL_JSON"
SET_OUT=$(api PATCH /api/settings '{"public_host":"upgrade.example.com"}')
case "$SET_OUT" in *'"ok":true'*) : ;; *) die "写入设置失败：$SET_OUT" ;; esac
SCHED_OUT=$(api POST "/api/tunnels/$TID/schedules" \
  '{"action":"on","cron":"0 3 * * *","enabled":false,"note":"upgrade-keep"}')
SID=$(printf '%s' "$SCHED_OUT" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
[ -n "$SID" ] || die "建定时规则失败：$SCHED_OUT"

"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client-1.log" 2>&1 &
CLIENT_PID=$!
PIDS+=($CLIENT_PID)
wait_client_tunnels "$LOGS/client-1.log" 1 || die "客户端未应用隧道表"
wait_tunnel_running
run_bench pre
ok "升级前：客户端在线、隧道 #$TID running、bench 校验一致（接入码 ${#INVITE} 字符）"

# 记下升级前接入码（明文只在本脚本内存里），并确认 0006 / 0007 表与索引已建
"$PY" - "$RUN/data/frl.db" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
tables = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
assert "api_tokens" in tables, "当前版本应有 0006 建出的 api_tokens"
assert "command_logs" in tables, "当前版本应有 0007 建出的 command_logs"
indexes = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='index'")}
assert "idx_api_tokens_token_hash" in indexes, "当前版本应有 0006 建的 idx_api_tokens_token_hash"
assert "idx_command_logs_client" in indexes, "当前版本应有 0007 建的 idx_command_logs_client"
versions = [row[0] for row in con.execute("SELECT version FROM _sqlx_migrations ORDER BY version")]
assert versions == [1, 2, 3, 4, 5, 6, 7], f"迁移版本应为 1..7，实际 {versions}"
con.close()
PY
ok "升级前库为最新迁移（1..7，api_tokens 与 command_logs 均已建）"

step "2. 停服并退回 0005 schema（模拟 0.1.14 发布库）"
stop_pid "$CLIENT_PID"
stop_pid "$SERVER_PID"
"$PY" - "$RUN/data/frl.db" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute("DROP INDEX IF EXISTS idx_api_tokens_token_hash")
con.execute("DROP TABLE IF EXISTS api_tokens")
con.execute("DROP INDEX IF EXISTS idx_command_logs_client")
con.execute("DROP TABLE IF EXISTS command_logs")
con.execute("DELETE FROM _sqlx_migrations WHERE version IN (6, 7)")
con.commit()
versions = [row[0] for row in con.execute("SELECT version FROM _sqlx_migrations ORDER BY version")]
assert versions == [1, 2, 3, 4, 5], f"回退后迁移记录应为 1..5，实际 {versions}"
tables = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
assert "api_tokens" not in tables, "旧库不应有 api_tokens"
assert "command_logs" not in tables, "旧库不应有 command_logs"
indexes = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='index'")}
assert "idx_api_tokens_token_hash" not in indexes, "旧库不应有 idx_api_tokens_token_hash"
assert "idx_command_logs_client" not in indexes, "旧库不应有 idx_command_logs_client"
seq = {row[0] for row in con.execute("SELECT name FROM sqlite_sequence")}
assert "api_tokens" not in seq and "command_logs" not in seq, f"旧库自增序列不应残留新表：{seq}"
con.close()
PY
ok "库已退回 0005（无 api_tokens / command_logs 及其索引与自增序列，迁移记录 1..5）"

step "3. 当前二进制启动：自动迁移 0006 + 0007，数据 / 接入码 / 隧道原样保留"
start_server 2
START2_LOG="$LOGS/server-2.log"
"$PY" - "$RUN/data/frl.db" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
versions = [row[0] for row in con.execute("SELECT version FROM _sqlx_migrations ORDER BY version")]
assert versions == [1, 2, 3, 4, 5, 6, 7], f"启动后应自动迁移到 7，实际 {versions}"
tables = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
assert "api_tokens" in tables, "启动后 0006 表 api_tokens 应存在"
assert "command_logs" in tables, "启动后 0007 表 command_logs 应存在"
indexes = {row[0] for row in con.execute("SELECT name FROM sqlite_master WHERE type='index'")}
assert "idx_api_tokens_token_hash" in indexes, "启动后 idx_api_tokens_token_hash 应存在"
assert "idx_command_logs_client" in indexes, "启动后 idx_command_logs_client 应存在"
cols = [row[1] for row in con.execute("PRAGMA table_info(command_logs)")]
expect = [
    "id", "client_id", "session_id", "argv", "timeout_ms", "status", "reason",
    "exit_code", "signal", "duration_ms", "stdout", "stderr", "stdout_bytes",
    "stderr_bytes", "truncated", "omitted_bytes", "late", "actor",
    "issued_at", "accepted_at", "finished_at",
]
assert cols == expect, f"command_logs 列不符：{cols}"
con.close()
PY
ok "自动执行 0006 + 0007（迁移记录 1..7，api_tokens / command_logs 及其索引与列均重建）"

CLIENTS=$(api GET /api/clients)
case "$CLIENTS" in *'"name":"upgrade-c"'*) : ;; *) die "升级后客户端丢失：$CLIENTS" ;; esac
TUNNELS=$(api GET /api/tunnels)
case "$TUNNELS" in *'"name":"t1"'*) : ;; *) die "升级后隧道丢失：$TUNNELS" ;; esac
SETTINGS=$(api GET /api/settings)
case "$SETTINGS" in *'"public_host":"upgrade.example.com"'*) : ;; *) die "升级后设置丢失：$SETTINGS" ;; esac
SCHEDS=$(api GET "/api/tunnels/$TID/schedules")
case "$SCHEDS" in *'"note":"upgrade-keep"'*) : ;; *) die "升级后定时规则丢失：$SCHEDS" ;; esac
wait_tunnel_running
ok "客户端 / 隧道 / 设置 / 定时规则原样保留，隧道自动恢复 running"

"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client-2.log" 2>&1 &
CLIENT_PID=$!
PIDS+=($CLIENT_PID)
wait_client_tunnels "$LOGS/client-2.log" 1 || die "原接入码升级后无法接入（客户端未应用隧道表）"
run_bench post
ok "原接入码升级后仍可接入，bench ${BYTES} 字节 × 2 连接校验一致"

# 迁移后的新表可正常写入（0006 / 0007 不只是建了空壳）
TOKEN_OUT=$("$FRL" --config frl.toml api-token create --name upgrade-check --scope health:read 2>&1) \
  || die "升级后新建 API 令牌失败：$TOKEN_OUT"
"$FRL" --config frl.toml api-token list >"$LOGS/api-token-list.log" 2>&1 \
  || die "升级后列出 API 令牌失败：$(cat "$LOGS/api-token-list.log")"
grep -q 'upgrade-check' "$LOGS/api-token-list.log" || die "升级后新建的 API 令牌未列出"
ok "升级后 0006 新表可写（新建 API 令牌并列出）"

CID=$(api GET /api/clients | "$PY" -c "
import json,sys
items=json.load(sys.stdin)['items']
print(next(c['id'] for c in items if c['name']=='upgrade-c'))
") || die "未解析到客户端 upgrade-c 的 id"
# command_logs 重建后不只存在：写入一条探测记录，再经 REST 历史接口读回
"$PY" - "$RUN/data/frl.db" "$CID" <<'PY'
import sqlite3, sys, time
con = sqlite3.connect(sys.argv[1])
con.execute(
    "INSERT INTO command_logs (client_id, argv, timeout_ms, status, actor, issued_at) "
    "VALUES (?, ?, 1000, 'ok', 'upgrade-e2e', ?)",
    (int(sys.argv[2]), '["upgrade-probe"]', int(time.time() * 1000)),
)
con.commit()
con.close()
PY
HIST=$(api GET "/api/clients/$CID/commands")
case "$HIST" in *'upgrade-probe'*) : ;; *) die "升级后 command_logs 历史查询异常：$HIST" ;; esac
ok "升级后 0007 新表可写可读（command_logs 探测记录经 REST 历史返回）"

step "4. 未来版本迁移记录必须被拒绝（不能半路迁坏库）"
stop_pid "$CLIENT_PID"
stop_pid "$SERVER_PID"
"$PY" - "$RUN/data/frl.db" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute(
    """INSERT INTO _sqlx_migrations
       (version, description, installed_on, success, checksum, execution_time)
       VALUES (9999, 'future-schema', CURRENT_TIMESTAMP, 1, X'00', 1)"""
)
con.commit()
con.close()
PY
if "$FRL" --config frl.toml endpoint list >"$LOGS/future-start.log" 2>&1; then
  die "未来版本库（迁移 9999）竟然启动成功：$(cat "$LOGS/future-start.log")"
fi
grep -q '当前二进制只认识' "$LOGS/future-start.log" \
  || die "拒绝文案未提示当前二进制认识的迁移范围：$(cat "$LOGS/future-start.log")"
grep -q '9999' "$LOGS/future-start.log" \
  || die "拒绝文案未给出已执行到的版本 9999：$(cat "$LOGS/future-start.log")"
ok "未来版本库被拒绝且提示可达版本（拒绝文案含 9999）"

step "通过（升级演练：旧 schema 自动迁移 / 数据与接入码保留 / 未来版本库被拒绝）"
