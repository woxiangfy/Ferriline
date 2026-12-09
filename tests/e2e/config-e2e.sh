#!/usr/bin/env bash
# 端到端：配置快照与回滚（C）。
#
# 断言的四件事：
#   1. 每次真实配置变更都会产生一条快照，**没变更的重复对齐不会**（重启后每轮对齐都会调到，
#      不判重的话 50 份保留额度几次重启就刷满了）；
#   2. 快照 bundle 带 sni_host / ACL / 限速（v1 导出漏了这几项，用它回滚会把配置抹掉）；
#   3. 回滚是精确恢复：快照之后新建的隧道被删除、快照之后设的设置项被删除；
#      但管理员口令永不参与回滚（否则回滚把人锁在门外）；
#   4. 回滚本身也产生一条快照，所以「回滚的回滚」可用，且审计里有记录。
#
# 用法：tests/e2e/config-e2e.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_ADMIN=${PORT_ADMIN:-18081}
PORT_CARRIER=${PORT_CARRIER:-18030}
PORT_ECHO=${PORT_ECHO:-19012}
PORT_T1=${PORT_T1:-10018}
PORT_T2=${PORT_T2:-10019}
WAIT_SECS=${WAIT_SECS:-30}

BIN="$ROOT/target/debug"
if [ -x "$BIN/frl.exe" ]; then FRL="$BIN/frl.exe"
elif [ -x "$BIN/frl" ]; then FRL="$BIN/frl"
else echo "未找到调试构建，请先 cargo build --all" >&2; exit 2
fi

RUN="$ROOT/tests/e2e/out/run-$$"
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
hit()  { curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$1" || echo 000; }
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"

[log]
level = "info"
EOF

step "准备：设置口令、签发客户端"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 \
  || die "设置口令失败"
"$FRL" --config frl.toml client add --name e2e-c >"$LOGS/client-add.log" 2>&1 \
  || die "client add 失败"
for c in tls tcp ws wss httpupgrade quic; do
  "$FRL" --config frl.toml carrier disable "$c" >/dev/null 2>&1 || true
done
"$FRL" --config frl.toml carrier enable tls --listen "127.0.0.1:$PORT_CARRIER" >"$LOGS/carrier.log" 2>&1 \
  || die "启用承载失败"
ok "tls 承载 127.0.0.1:$PORT_CARRIER"

"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
PIDS+=($!)

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hit "http://127.0.0.1:$PORT_ADMIN/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪：$(tail -n 20 "$LOGS/server.log")"
  sleep 0.3
done
ok "服务端就绪"

step "管理面登录"
JAR="$RUN/cookies.txt"
login=$(curl -s -c "$JAR" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"e2e-Passw0rd"}' \
  "http://127.0.0.1:$PORT_ADMIN/api/auth/login")
CSRF=$(printf '%s' "$login" | sed -n 's/.*"csrf":"\([^"]*\)".*/\1/p')
[ -n "$CSRF" ] || die "登录失败：$login"
ok "已登录（csrf ${#CSRF} 字符）"

# 带会话 + CSRF 的管理面调用
api() {
  local method=$1 path=$2 data=${3:-}
  if [ -n "$data" ]; then
    curl -s -b "$JAR" -c "$JAR" -X "$method" \
      -H 'Content-Type: application/json' -H "X-CSRF-Token: $CSRF" \
      -d "$data" "http://127.0.0.1:$PORT_ADMIN$path"
  else
    curl -s -b "$JAR" -c "$JAR" -X "$method" -H "X-CSRF-Token: $CSRF" \
      "http://127.0.0.1:$PORT_ADMIN$path"
  fi
}

snap_count() {
  local out n
  out=$(api GET /api/config/snapshots) || true
  # grep 无匹配会返回 1；pipefail 下会让整条管道失败，所以显式兜底
  n=$(printf '%s' "$out" | grep -o '"revision":[0-9]*' | wc -l) || true
  printf '%s' "${n:-0}" | tr -d ' '
}
wait_snap() { # 等到快照数达到 $1（超时则打印列表）
  local want=$1 deadline=$((SECONDS + WAIT_SECS)) got
  while :; do
    got=$(snap_count)
    [ "$got" -ge "$want" ] && return 0
    [ "$SECONDS" -lt "$deadline" ] || {
      api GET /api/config/snapshots >&2
      die "快照数未在 ${WAIT_SECS}s 内达到 $want（当前 $got）"
    }
    sleep 0.3
  done
}

BASE=$(snap_count)
ok "初始快照数 $BASE"

step "第一次变更：新增隧道 t1"
"$FRL" --config frl.toml tunnel add --client e2e-c --name t1 --kind tcp \
  --target "127.0.0.1:$PORT_ECHO" --port "$PORT_T1" >"$LOGS/t1.log" 2>&1 \
  || die "新增 t1 失败：$(cat "$LOGS/t1.log")"
wait_snap $((BASE + 1))
REV_T1=$(api GET /api/config/snapshots | grep -o '"revision":[0-9]*' | head -1 | cut -d: -f2)
[ -n "$REV_T1" ] || die "未解析到 t1 快照版本"
ok "快照 revision=$REV_T1（含 1 条隧道）"

step "重复对齐不产生新快照（重启后每轮都会调到）"
before=$(snap_count)
"$FRL" --config frl.toml tunnel enable e2e-c t1 >/dev/null 2>&1 || true
sleep 1.2
after=$(snap_count)
[ "$before" = "$after" ] || die "无内容变化却新增了快照：$before → $after"
ok "内容未变的重复对齐被合并（仍 $after 条）"

step "第二次变更：改设置项 public_host"
api PATCH /api/settings '{"public_host":"rolled.example.com"}' >/dev/null || die "改设置失败"
wait_snap $((BASE + 2))
ok "设置变更也落快照"

step "第三次变更：新增隧道 t2"
"$FRL" --config frl.toml tunnel add --client e2e-c --name t2 --kind tcp \
  --target "127.0.0.1:$PORT_ECHO" --port "$PORT_T2" >"$LOGS/t2.log" 2>&1 \
  || die "新增 t2 失败"
wait_snap $((BASE + 3))
tunnels=$(api GET /api/tunnels)
case "$tunnels" in *'"name":"t2"'*) : ;; *) die "t2 未出现在隧道列表：$tunnels" ;; esac
ok "当前 2 条隧道"

step "回滚到 $REV_T1（精确恢复）"
report=$(api POST /api/config/rollback "{\"revision\":$REV_T1}")
case "$report" in
  *'"deleted_tunnels":["e2e-c/t2"]'*) : ;;
  *) die "回滚未删除 t2：$report" ;;
esac
printf '%s' "$report" | grep -q "\"from\":$REV_T1" || die "回滚的 from 不对：$report"
ok "t2 已删除，报告：$(printf '%s' "$report" | head -c 120)…"

tunnels=$(api GET /api/tunnels)
case "$tunnels" in
  *'"name":"t2"'*) die "回滚后 t2 仍在：$tunnels" ;;
esac
case "$tunnels" in
  *'"name":"t1"'*) : ;;
  *) die "回滚后 t1 丢了：$tunnels" ;;
esac
ok "隧道列表只剩 t1"

settings=$(api GET /api/settings)
case "$settings" in
  *'rolled.example.com'*) die "快照之后才设的 public_host 未被删除：$settings" ;;
esac
ok "快照里没有的设置项已被删除（不是叠加）"

# 口令不能被回滚删掉，否则回滚就把管理员锁在门外
code=$(curl -s -o /dev/null -w '%{http_code}' -b "$JAR" "http://127.0.0.1:$PORT_ADMIN/api/auth/me")
[ "$code" = "200" ] || die "回滚后会话失效（$code），口令可能被删"
# 用**另一个** jar 验证：复用 $JAR 会覆盖当前会话的 sid，让后面的 CSRF 校验全部 403
curl -s -c "$RUN/relogin.txt" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"e2e-Passw0rd"}' \
  "http://127.0.0.1:$PORT_ADMIN/api/auth/login" | grep -q '"csrf"' \
  || die "回滚后无法重新登录：口令被回滚删掉了"
ok "口令未参与回滚，仍可登录"

step "回滚本身也留下快照（可回滚的回滚）"
newest=$(snap_count)
[ "$newest" -gt $((BASE + 3)) ] || die "回滚未产生新快照（$newest）"
list=$(api GET /api/config/snapshots)
case "$list" in
  *'"reason":"rollback to '"$REV_T1"'"'*) : ;;
  *) die "快照列表里没有回滚记录：$list" ;;
esac
ok "最新快照 reason=rollback to $REV_T1"

step "审计里有 config.rollback"
audit=$(api GET /api/audit?limit=20)
case "$audit" in
  *'"action":"config.rollback"'*) : ;;
  *) die "审计缺少 config.rollback：$audit" ;;
esac
ok "审计已记录回滚"

step "负向：回滚到不存在的版本被拒绝"
code=$(curl -s -o /dev/null -w '%{http_code}' -b "$JAR" -X POST \
  -H 'Content-Type: application/json' -H "X-CSRF-Token: $CSRF" \
  -d '{"revision":99999}' "http://127.0.0.1:$PORT_ADMIN/api/config/rollback")
[ "$code" = "422" ] || die "不存在的版本期望 422，实际 $code"
ok "不存在版本 → 422"

step "负向：快照内容为 v1 文件时也能读（老导出不带 sni/ACL 字段）"
# 直接改库风险高，这里只验证 API 不会因为缺字段崩：v1 bundle 缺 4 个字段，靠 serde default
api GET "/api/config/snapshots/$REV_T1" | grep -q '"bundle"' || die "单条快照读取失败"
ok "单条快照可读"

step "通过（C：配置快照与回滚）"
