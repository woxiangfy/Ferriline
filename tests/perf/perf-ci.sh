#!/usr/bin/env bash
# 性能回归基线（供 .github/workflows/perf.yml 调用，也可本机手动跑）。
#
# 固定口径：release 构建、wss 承载、单客户端、TCP 大流 / TCP 短连接 / UDP 回显 三个场景，
# 每场景 3 轮取中位。结果写到 tests/perf/out/：
#   result.json  机器可读明细
#   summary.md   Markdown 表格（workflow 追加到 Job Summary）
#   run-<pid>/   每轮原始日志与临时库（out/ 已 gitignore）
#
# 用法：
#   cargo build --release --all
#   bash tests/perf/perf-ci.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

PORT_CARRIER=${PORT_CARRIER:-18124}
PORT_ADMIN=${PORT_ADMIN:-18180}
PORT_TUNNEL=${PORT_TUNNEL:-10112}
PORT_ECHO=${PORT_ECHO:-19112}
PORT_TUNNEL_UDP=${PORT_TUNNEL_UDP:-10113}
PORT_ECHO_UDP=${PORT_ECHO_UDP:-19113}
WAIT_SECS=${WAIT_SECS:-30}

# 场景参数固定写在脚本里：改口径必须同步 docs/performance-and-stability.md
ROUNDS=3
TP_BYTES=134217728   # TCP 大流：128 MiB / 连接
TP_CONNS=8
SC_BYTES=1024        # TCP 短连接：1 KiB / 连接
SC_CONNS=2000
UDP_COUNT=5000       # UDP 回显：每会话包数（udp-bench 耗时两位小数，需拉长到 ~1s 才有分辨率）
UDP_SIZE=512         # 单包字节（含 8 字节序号）
UDP_SESSIONS=4

BIN="$ROOT/target/release"
if [ -x "$BIN/frl" ]; then
  FRL="$BIN/frl"; FRLC="$BIN/frlc"
elif [ -x "$BIN/frl.exe" ]; then
  FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
else
  echo "未找到 release 构建（先 cargo build --release --all）" >&2
  exit 2
fi

OUT="$ROOT/tests/perf/out"
RUN="$OUT/run-$$"
LOGS="$RUN/logs"
mkdir -p "$LOGS"
rm -f "$OUT/result.json" "$OUT/summary.md"

PIDS=()
SERVER_PID=""
CLIENT_PID=""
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
  exit "$code"
}
trap cleanup EXIT

step() { printf '\n[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { echo "  FAIL- $*" >&2; exit 1; }
hit() { curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$1" 2>/dev/null || true; }
body() { curl -s --max-time 3 "$1" 2>/dev/null || true; }
metric() { body "http://127.0.0.1:$PORT_ADMIN/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }

TICK=$(getconf CLK_TCK 2>/dev/null || echo 100)
proc_ticks() { awk '{print $14 + $15}' "/proc/$1/stat" 2>/dev/null || true; }
cpu_secs() { # before after -> 秒（两位小数；无 /proc 时输出 0.00）
  local before=$1 after=$2
  if [ -n "$before" ] && [ -n "$after" ]; then
    awk -v d="$((after - before))" -v h="$TICK" 'BEGIN { printf "%.2f", d / h }'
  else
    echo "0.00"
  fi
}
rss_kib() { # 优先 /proc（Linux 与 MSYS 都有 VmRSS），取不到再退回 ps
  local v=""
  v=$(awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || true)
  if [ -z "$v" ]; then
    v=$(ps -o rss= -p "$1" 2>/dev/null | tr -d ' ' || true)
  fi
  printf '%s' "$v"
}
median() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END { if (NR % 2) print a[(NR + 1) / 2]; else printf "%.2f", (a[NR / 2] + a[NR / 2 + 1]) / 2 }'; }

cd "$RUN"
cat > frl.toml <<EOF
data_dir = "data"

[admin]
bind = "127.0.0.1:$PORT_ADMIN"
path = "/"

[log]
level = "info"
EOF

step "准备：接入点 127.0.0.1:$PORT_CARRIER（wss）"
"$FRL" --config frl.toml endpoint methods 1 wss >"$LOGS/endpoint.log" 2>&1 || die "设置接入方式失败"
"$FRL" --config frl.toml endpoint listen 1 "127.0.0.1:$PORT_CARRIER" >>"$LOGS/endpoint.log" 2>&1 || die "接入点监听设置失败"

step "启动 echo（TCP/UDP）与服务端"
"$FRL" --config frl.toml admin set-password --password "e2e-Passw0rd" >"$LOGS/pass.log" 2>&1 || die "设置管理员口令失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo-tcp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --udp --listen "127.0.0.1:$PORT_ECHO_UDP" >"$LOGS/echo-udp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
SERVER_PID=$!
PIDS+=("$SERVER_PID")

deadline=$((SECONDS + WAIT_SECS))
until [ "$(hit "http://127.0.0.1:$PORT_ADMIN/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪"
  sleep 0.3
done

step "建客户端与 TCP/UDP 隧道"
. "$ROOT/tests/e2e/lib/admin.sh"
admin_login || die "管理面登录失败"
# 压测期间临时放开保护性默认值（与 docs/stress-test-m8.txt 同口径）：
# 默认 accept_rate_per_tunnel=200 会把突发 2000 连接按设计丢弃、max_streams_per_client=4096
# 也低于 UDP 复用的上限；这些阈值本身就是被测对象之外的保护闸，不能让它们污染基线。
api PATCH /api/security '{"accept_rate_per_tunnel":0,"max_streams_per_client":65535,"max_conns_per_ip":65535,"max_conns_global":65535}' \
  | grep -q '"accept_rate_per_tunnel":0' || die "放开压测用安全策略失败"
INVITE=$(create_client perf-a) || die "建客户端失败"
create_tunnel perf-a tcp-tp tcp "127.0.0.1:$PORT_ECHO" "$PORT_TUNNEL" | grep -q '"id"' || die "创建 TCP 隧道失败"
create_tunnel perf-a udp-echo udp "127.0.0.1:$PORT_ECHO_UDP" "$PORT_TUNNEL_UDP" | grep -q '"id"' || die "创建 UDP 隧道失败"

"$FRLC" --token "$INVITE" --server "127.0.0.1:$PORT_CARRIER" >"$LOGS/client.log" 2>&1 &
CLIENT_PID=$!
PIDS+=("$CLIENT_PID")

deadline=$((SECONDS + WAIT_SECS))
until [ "$(metric frl_clients_online)" = "1" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "客户端未在 ${WAIT_SECS}s 内上线"
  sleep 0.3
done
wait_client_tunnels "$LOGS/client.log" 2 || die "客户端未应用隧道表"

# ── 场景 1：TCP 大流 ──────────────────────────────────────────────
step "TCP 大流：${TP_BYTES} 字节 × ${TP_CONNS} 连接 × ${ROUNDS} 轮"
TP_MIB=(); TP_SEC=(); TP_SCPU=(); TP_CCPU=()
for i in $(seq 1 "$ROUNDS"); do
  log="$LOGS/tcp-throughput-$i.log"
  s0=$(proc_ticks "$SERVER_PID"); c0=$(proc_ticks "$CLIENT_PID")
  "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$TP_BYTES" --conns "$TP_CONNS" >"$log" 2>&1 \
    || { cat "$log" >&2; die "TCP 大流第 $i 轮失败"; }
  grep -q '校验一致' "$log" || die "TCP 大流第 $i 轮未输出校验一致"
  line=$(grep '完成：' "$log" | tail -1)
  TP_MIB+=("$(sed -n 's/.*平均 \([0-9.]*\) MiB\/s.*/\1/p' <<<"$line")")
  TP_SEC+=("$(sed -n 's/.*耗时 \([0-9.]*\)s.*/\1/p' <<<"$line")")
  s1=$(proc_ticks "$SERVER_PID"); c1=$(proc_ticks "$CLIENT_PID")
  TP_SCPU+=("$(cpu_secs "$s0" "$s1")")
  TP_CCPU+=("$(cpu_secs "$c0" "$c1")")
  echo "  第 $i 轮：$line"
done

# ── 场景 2：TCP 短连接 ────────────────────────────────────────────
step "TCP 短连接：${SC_BYTES} 字节 × ${SC_CONNS} 连接 × ${ROUNDS} 轮"
SC_MIB=(); SC_SEC=(); SC_SCPU=(); SC_CCPU=()
for i in $(seq 1 "$ROUNDS"); do
  log="$LOGS/tcp-short-$i.log"
  s0=$(proc_ticks "$SERVER_PID"); c0=$(proc_ticks "$CLIENT_PID")
  "$FRL" --config frl.toml bench --addr "127.0.0.1:$PORT_TUNNEL" --bytes "$SC_BYTES" --conns "$SC_CONNS" >"$log" 2>&1 \
    || { cat "$log" >&2; die "TCP 短连接第 $i 轮失败"; }
  grep -q '校验一致' "$log" || die "TCP 短连接第 $i 轮未输出校验一致"
  line=$(grep '完成：' "$log" | tail -1)
  SC_MIB+=("$(sed -n 's/.*平均 \([0-9.]*\) MiB\/s.*/\1/p' <<<"$line")")
  SC_SEC+=("$(sed -n 's/.*耗时 \([0-9.]*\)s.*/\1/p' <<<"$line")")
  s1=$(proc_ticks "$SERVER_PID"); c1=$(proc_ticks "$CLIENT_PID")
  SC_SCPU+=("$(cpu_secs "$s0" "$s1")")
  SC_CCPU+=("$(cpu_secs "$c0" "$c1")")
  echo "  第 $i 轮：$line"
done

# ── 场景 3：UDP 回显 ──────────────────────────────────────────────
step "UDP 回显：${UDP_SIZE} 字节 × ${UDP_COUNT} 包 × ${UDP_SESSIONS} 会话 × ${ROUNDS} 轮"
UDP_PPS=(); UDP_SEC=(); UDP_SCPU=(); UDP_CCPU=()
for i in $(seq 1 "$ROUNDS"); do
  log="$LOGS/udp-echo-$i.log"
  s0=$(proc_ticks "$SERVER_PID"); c0=$(proc_ticks "$CLIENT_PID")
  "$FRL" --config frl.toml udp-bench --addr "127.0.0.1:$PORT_TUNNEL_UDP" \
    --count "$UDP_COUNT" --size "$UDP_SIZE" --sessions "$UDP_SESSIONS" >"$log" 2>&1 \
    || { cat "$log" >&2; die "UDP 回显第 $i 轮失败"; }
  line=$(grep '完成：' "$log" | tail -1)
  secs=$(sed -n 's/.*耗时 \([0-9.]*\)s.*/\1/p' <<<"$line")
  pps=$(awk -v n="$((UDP_COUNT * UDP_SESSIONS))" -v s="$secs" 'BEGIN { printf "%.0f", n / s }')
  UDP_SEC+=("$secs"); UDP_PPS+=("$pps")
  s1=$(proc_ticks "$SERVER_PID"); c1=$(proc_ticks "$CLIENT_PID")
  UDP_SCPU+=("$(cpu_secs "$s0" "$s1")")
  UDP_CCPU+=("$(cpu_secs "$c0" "$c1")")
  echo "  第 $i 轮：$line（${pps} 包/秒）"
done

# ── 汇总 ─────────────────────────────────────────────────────────
TP_MED=$(median "${TP_MIB[@]}")
SC_MED=$(median "${SC_MIB[@]}")
UDP_MED=$(median "${UDP_PPS[@]}")
# 数组为空时 median 收到单个 0，不会触发 set -u
TP_SCPU_MED=$(median "${TP_SCPU[@]:-0}")
TP_CCPU_MED=$(median "${TP_CCPU[@]:-0}")
SC_SCPU_MED=$(median "${SC_SCPU[@]:-0}")
SC_CCPU_MED=$(median "${SC_CCPU[@]:-0}")
UDP_SCPU_MED=$(median "${UDP_SCPU[@]:-0}")
UDP_CCPU_MED=$(median "${UDP_CCPU[@]:-0}")
SERVER_RSS=$(rss_kib "$SERVER_PID")
CLIENT_RSS=$(rss_kib "$CLIENT_PID")

COMMIT=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
VERSION=$("$FRL" --version 2>/dev/null | head -1 || echo unknown)
CPU_COUNT=$(nproc 2>/dev/null || echo unknown)
UNAME=$(uname -srm)
NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
RUNNER="${RUNNER_NAME:-local}"

cat > "$OUT/summary.md" <<EOF
## 性能基线（release / wss / 单客户端，${ROUNDS} 轮取中位）

- 运行环境：${RUNNER} · ${UNAME} · ${CPU_COUNT} vCPU
- 版本：${VERSION} · commit \`${COMMIT}\` · ${NOW}
- 场景固定：TCP 大流 ${TP_BYTES}B×${TP_CONNS} 连接 / TCP 短连接 ${SC_BYTES}B×${SC_CONNS} 连接 / UDP 回显 ${UDP_SIZE}B×${UDP_COUNT} 包×${UDP_SESSIONS} 会话

| 场景 | 中位吞吐 | 耗时样本 (s) | 服务端 CPU (s) | 客户端 CPU (s) | 原始样本 |
| --- | --- | --- | --- | --- | --- |
| TCP 大流 | ${TP_MED} MiB/s | ${TP_SEC[*]} | ${TP_SCPU_MED} | ${TP_CCPU_MED} | ${TP_MIB[*]} MiB/s |
| TCP 短连接 | ${SC_MED} MiB/s | ${SC_SEC[*]} | ${SC_SCPU_MED} | ${SC_CCPU_MED} | ${SC_MIB[*]} MiB/s |
| UDP 回显 | ${UDP_MED} pps | ${UDP_SEC[*]} | ${UDP_SCPU_MED} | ${UDP_CCPU_MED} | ${UDP_PPS[*]} pps |

- 结束时 RSS：服务端 ${SERVER_RSS} KiB · 客户端 ${CLIENT_RSS} KiB
- 结果仅作趋势参考：共享 runner 抖动大，不做阈值门禁。
EOF

cat > "$OUT/result.json" <<EOF
{
  "time_utc": "${NOW}",
  "commit": "${COMMIT}",
  "version": "${VERSION}",
  "runner": "${RUNNER}",
  "uname": "${UNAME}",
  "cpus": "${CPU_COUNT}",
  "rounds": ${ROUNDS},
  "scenarios": {
    "tcp_throughput": {
      "bytes": ${TP_BYTES}, "conns": ${TP_CONNS},
      "mib_per_s_samples": [$(printf '"%s",' "${TP_MIB[@]}" | sed 's/,$//')],
      "seconds_samples": [$(printf '%s,' "${TP_SEC[@]}" | sed 's/,$//')],
      "mib_per_s_median": ${TP_MED},
      "server_cpu_secs_median": ${TP_SCPU_MED},
      "client_cpu_secs_median": ${TP_CCPU_MED}
    },
    "tcp_short": {
      "bytes": ${SC_BYTES}, "conns": ${SC_CONNS},
      "mib_per_s_samples": [$(printf '"%s",' "${SC_MIB[@]}" | sed 's/,$//')],
      "seconds_samples": [$(printf '%s,' "${SC_SEC[@]}" | sed 's/,$//')],
      "mib_per_s_median": ${SC_MED},
      "server_cpu_secs_median": ${SC_SCPU_MED},
      "client_cpu_secs_median": ${SC_CCPU_MED}
    },
    "udp_echo": {
      "count": ${UDP_COUNT}, "size": ${UDP_SIZE}, "sessions": ${UDP_SESSIONS},
      "pps_samples": [$(printf '%s,' "${UDP_PPS[@]}" | sed 's/,$//')],
      "seconds_samples": [$(printf '%s,' "${UDP_SEC[@]}" | sed 's/,$//')],
      "pps_median": ${UDP_MED},
      "server_cpu_secs_median": ${UDP_SCPU_MED},
      "client_cpu_secs_median": ${UDP_CCPU_MED}
    }
  },
  "server_rss_kib": "${SERVER_RSS}",
  "client_rss_kib": "${CLIENT_RSS}"
}
EOF

step "完成：结果在 ${OUT}/summary.md 与 ${OUT}/result.json"
cat "$OUT/summary.md"
