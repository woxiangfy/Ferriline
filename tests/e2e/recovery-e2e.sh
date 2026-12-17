#!/usr/bin/env bash
# 端到端：灾备闭环——备份 → 校验 → 删库 → 恢复 → 配置导入导出。
#
# 断言：
#   1. 服务端运行中 `frl db backup` 能生成一致性快照（VACUUM INTO，不需要停服），
#      `frl db check` 对备份给出「完整性 ok」与 schema 版本；
#   2. 目标库已存在时不加 `--force` 的 `db restore` 必须拒绝（防「恢复」变「数据全丢」）；
#   3. 删掉 frl.db 后 `db restore --force` 能把客户端、隧道、设置项、接入点全部带回，
#      重启服务端后客户端可用**原接入码**上线（token 哈希随库恢复），数据面校验一致；
#   4. `frl config export` 产物能被 `--dry-run` 预演并实际导入；导入按名字 upsert，
#      不删除导出之后新增的客户端，也不会产生重名行；
#   5. `db check` 面对非 SQLite 文件必须失败。
#
# 说明：只删 `frl.db`（含 -wal / -shm），保留 `data/tls`——自签证书不在库里，
# 它的轮换（新接入码）是另一条路径，这里不混进来。
#
# 用法：
#   tests/e2e/recovery-e2e.sh
#   KEEP=1 tests/e2e/recovery-e2e.sh      # 保留现场
#
# 端口约定（AGENTS.md 4.3）：管理面 18xxx、接入点 18xxx、公网端口 100xx、内网目标 19xxx。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18086}
PORT_AP=${PORT_AP:-18036}
PORT_TUNNEL=${PORT_TUNNEL:-10039}
PORT_ECHO=${PORT_ECHO:-19039}
BYTES=${BYTES:-1048576}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"; FRLC="$BIN/frlc"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/recovery-run-$$"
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
hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 2 "$1" 2>/dev/null || true; }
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
  deadline=$((SECONDS + 5))
  while [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
    [ "$SECONDS" -lt "$deadline" ] || die "服务端停止后 /v1/healthz 仍可访问"
    sleep 0.2
  done
}

step "准备：接入点 127.0.0.1:$PORT_AP、管理员口令、echo"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_AP" >"$LOGS/endpoint.log" 2>&1 \
  || die "接入点监听设置失败：$(cat "$LOGS/endpoint.log")"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置管理员口令失败"
# 探针 /v1/healthz 与指标 /v1/metrics 只认 Bearer 令牌：CLI 现场建一条（明文只打印一次）
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token e2e-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)

step "首次启动并造数据"
start_server 1
ok "服务端就绪"

admin_login || die "管理面登录失败"
INVITE=$(create_client e2e-r) || die "建客户端失败"
create_tunnel e2e-r t1 tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL" >"$LOGS/tunnel.log" 2>&1 \
  || die "建隧道失败：$(cat "$LOGS/tunnel.log")"
api PATCH /api/settings '{"public_host":"recover.example.com"}' >/dev/null || die "改设置失败"
ok "客户端 e2e-r、隧道 t1、设置 public_host 已写入"

# 先让数据面跑一轮，证明备份/恢复前后是同一条隧道在转发
"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client.log" 2>&1 &
PIDS+=($!)
deadline=$((SECONDS + WAIT_SECS))
# 在线客户端数按客户端去重（一个客户端会同时持有 tcp 族与 udp 族两条会话）
until [ "$(metric frl_clients_online)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线：$(tail -n 20 "$LOGS/client.log")"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client.log" 1 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 1 >"$LOGS/bench-before.log" 2>&1 \
  || die "恢复前 bench 失败：$(tail -n 10 "$LOGS/bench-before.log")"
grep -q '校验一致' "$LOGS/bench-before.log" || die "恢复前字节校验不一致"
ok "恢复前数据面正常（$(tail -n 1 "$LOGS/bench-before.log")）"

step "运行中备份（不停服）"
"$FRL" --config frl.toml db backup --out "$RUN/backups" >"$LOGS/backup.log" 2>&1 \
  || die "db backup 失败：$(tail -n 10 "$LOGS/backup.log")"
grep -q '已备份' "$LOGS/backup.log" || die "db backup 输出异常：$(cat "$LOGS/backup.log")"
BACKUP=$(ls "$RUN"/backups/frl-*.db 2>/dev/null | head -n 1)
[ -n "$BACKUP" ] && [ -f "$BACKUP" ] || die "未找到备份文件：$(ls -la "$RUN"/backups 2>/dev/null)"
ok "备份 $(basename "$BACKUP")（$(wc -c <"$BACKUP" | tr -d ' ') 字节）"

step "校验备份：完整性与 schema 版本"
"$FRL" --config frl.toml db check "$BACKUP" >"$LOGS/check-backup.log" 2>&1 \
  || die "db check 备份失败：$(tail -n 10 "$LOGS/check-backup.log")"
grep -q '完整性：ok' "$LOGS/check-backup.log" || die "备份完整性不是 ok：$(cat "$LOGS/check-backup.log")"
grep -q 'schema 版本：' "$LOGS/check-backup.log" || die "未打印 schema 版本：$(cat "$LOGS/check-backup.log")"
ok "$(grep 'schema 版本：' "$LOGS/check-backup.log" | head -n 1)"

step "停服 → 无 --force 的恢复必须被拒绝"
stop_server
ok "服务端已停止（/v1/healthz 不再 200）"
if "$FRL" --config frl.toml db restore --in "$BACKUP" >"$LOGS/restore-noforce.log" 2>&1; then
  die "目标库已存在，未加 --force 竟然恢复成功"
fi
grep -q -- '--force' "$LOGS/restore-noforce.log" || die "拒绝文案未提示 --force：$(cat "$LOGS/restore-noforce.log")"
ok "无 --force → 拒绝覆盖"

step "删库 → 恢复"
rm -f data/frl.db data/frl.db-wal data/frl.db-shm
[ ! -f data/frl.db ] || die "frl.db 未能删除"
ok "frl.db 已删除（保留 data/tls）"
"$FRL" --config frl.toml db restore --in "$BACKUP" --force >"$LOGS/restore.log" 2>&1 \
  || die "db restore 失败：$(tail -n 10 "$LOGS/restore.log")"
grep -q '已恢复到' "$LOGS/restore.log" || die "db restore 输出异常：$(cat "$LOGS/restore.log")"
[ -f data/frl.db ] || die "恢复后 frl.db 不存在"
"$FRL" --config frl.toml db check >"$LOGS/check-restored.log" 2>&1 \
  || die "恢复后 db check 失败：$(tail -n 10 "$LOGS/check-restored.log")"
grep -q '完整性：ok' "$LOGS/check-restored.log" || die "恢复后完整性不是 ok"
ok "恢复完成且完整性 ok"

step "重启服务端：配置与资源必须全部回来"
start_server 2
admin_login || die "重启后管理面登录失败"
CLIENTS=$(api GET /api/clients)
case "$CLIENTS" in *'"name":"e2e-r"'*) : ;; *) die "客户端 e2e-r 未恢复：$CLIENTS" ;; esac
TUNNELS=$(api GET /api/tunnels)
case "$TUNNELS" in *'"name":"t1"'*) : ;; *) die "隧道 t1 未恢复：$TUNNELS" ;; esac
SETTINGS=$(api GET /api/settings)
case "$SETTINGS" in *'recover.example.com'*) : ;; *) die "设置 public_host 未恢复：$SETTINGS" ;; esac
ENDPOINTS=$(api GET /api/endpoints)
case "$ENDPOINTS" in *"127.0.0.1:$PORT_AP"*) : ;; *) die "接入点监听未恢复：$ENDPOINTS" ;; esac
ok "客户端 / 隧道 / 设置 / 接入点均已恢复"

step "原接入码重新上线并转发"
"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_AP" >"$LOGS/client-after.log" 2>&1 &
PIDS+=($!)
deadline=$((SECONDS + WAIT_SECS))
# 同上：按客户端去重，不按会话条数
until [ "$(metric frl_clients_online)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "恢复后客户端未上线（token 哈希可能没恢复）：$(tail -n 20 "$LOGS/client-after.log")"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client-after.log" 1 || die "客户端未在 ${WAIT_SECS}s 内应用隧道表"
"$FRL" bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$BYTES" --conns 1 >"$LOGS/bench-after.log" 2>&1 \
  || die "恢复后 bench 失败：$(tail -n 10 "$LOGS/bench-after.log")"
grep -q '校验一致' "$LOGS/bench-after.log" || die "恢复后字节校验不一致"
ok "原接入码可用且数据面校验一致"

step "配置导出 / 预演 / 导入"
"$FRL" --config frl.toml config export --out "$RUN/cfg.json" >"$LOGS/export.log" 2>&1 \
  || die "config export 失败：$(tail -n 10 "$LOGS/export.log")"
grep -q '已导出到' "$LOGS/export.log" || die "export 输出异常：$(cat "$LOGS/export.log")"
[ -s "$RUN/cfg.json" ] || die "导出文件为空"
"$FRL" --config frl.toml config import --in "$RUN/cfg.json" --dry-run >"$LOGS/import-dry.log" 2>&1 \
  || die "config import --dry-run 失败：$(tail -n 10 "$LOGS/import-dry.log")"
grep -q '将导入' "$LOGS/import-dry.log" || die "dry-run 未打印将导入的条目：$(cat "$LOGS/import-dry.log")"
ok "export / dry-run 正常"

# 导出之后新增的客户端不能被导入删掉（导入是 upsert，不是「覆盖整个库」）
create_client e2e-extra >/dev/null || die "建额外客户端失败"
"$FRL" --config frl.toml config import --in "$RUN/cfg.json" >"$LOGS/import.log" 2>&1 \
  || die "config import 失败：$(tail -n 10 "$LOGS/import.log")"
grep -q '导入完成' "$LOGS/import.log" || die "import 输出异常：$(cat "$LOGS/import.log")"
CLIENTS=$(api GET /api/clients)
case "$CLIENTS" in *'"name":"e2e-r"'*) : ;; *) die "导入后 e2e-r 消失：$CLIENTS" ;; esac
case "$CLIENTS" in *'"name":"e2e-extra"'*) : ;; *) die "导入把导出后新增的客户端删了：$CLIENTS" ;; esac
# 同名行只能有一条（upsert 不能变重复）
COUNT=$(printf '%s' "$CLIENTS" | grep -o '"name":"e2e-r"' | wc -l | tr -d ' ')
[ "$COUNT" = "1" ] || die "e2e-r 出现 $COUNT 条（导入产生了重复行）"
ok "导入完成，原条目更新、新增条目不丢（e2e-r × 1）"

step "负向：非 SQLite 文件的 db check 必须失败"
printf 'this is not a sqlite database' >"$RUN/bad.db"
if "$FRL" --config frl.toml db check "$RUN/bad.db" >"$LOGS/check-bad.log" 2>&1; then
  die "对非 SQLite 文件 db check 竟然成功"
fi
ok "非 SQLite 文件 → db check 失败"

step "通过（灾备闭环：备份 / 恢复 / 配置导入导出）"
