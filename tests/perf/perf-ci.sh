#!/usr/bin/env bash
# 性能回归基线（供 .github/workflows/perf.yml 调用，也可本机手动跑）。
#
# 固定口径：release 构建、wss 承载、单客户端基线（TCP 大流 / TCP 短连接 / UDP 回显），
# 每场景 3 轮取中位；可选 SCALE_CLIENTS="2 4" 追加「多客户端扩展性」场景（每客户端 TCP 大流）。
# 结果写到 tests/perf/out/：
#   result.json  机器可读明细
#   summary.md   Markdown 表格（workflow 追加到 Job Summary）
#   run-<pid>/   每轮原始日志与临时库（out/ 已 gitignore）
#
# 用法：
#   cargo build --release --all
#   bash tests/perf/perf-ci.sh
#   SCALE_CLIENTS="2 4" bash tests/perf/perf-ci.sh   # 含多客户端扩展性场景
#
# 环境变量覆盖（供 ab-bench.sh 做同机 A/B）：
#   BIN_DIR  release 二进制所在目录（默认 target/release，内置 frl / frlc）
#   OUT_DIR  结果输出目录（默认 tests/perf/out）
set -euo pipefail

# 短连接场景并发 20000：bench / frlc / frl 各自都要上万 fd。内核默认软上限常见 1024，
# 不抬会直接撞 "Too many open files"；抬不到 65536 就尽量抬到硬上限（场景失败时日志会写明原因）。
ulimit -n 65536 2>/dev/null || ulimit -n "$(ulimit -Hn 2>/dev/null || echo 1024)" 2>/dev/null || true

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
# 短连接整轮耗时不能只靠拉并发：本机回环临时端口约 2.8 万个，3 轮累计建连数必须明显小于它，
# 否则第 2/3 轮会因 TIME_WAIT 端口耗尽而越跑越慢（20000×3 实测 1.6s → 3.9s → 5.0s）。
# 6000×3 = 1.8 万留足余量，整轮约 0.4–0.6s，时间精度 ~2–3%（耗时两位小数）。
SC_CONNS=6000
UDP_COUNT=10000      # UDP 回显：每会话包数（udp-bench 耗时两位小数，整轮 ~1–3s 才有分辨率）
UDP_SIZE=512         # 单包字节（含 8 字节序号）
UDP_SESSIONS=4
# 可选多客户端扩展性场景：空格分隔的客户端数档位（如 "2 4"）；空则跳过
SCALE_CLIENTS=${SCALE_CLIENTS:-}
PORT_SCALE_BASE=${PORT_SCALE_BASE:-10120}

BIN="${BIN_DIR:-$ROOT/target/release}"
if [ -x "$BIN/frl" ]; then
  FRL="$BIN/frl"; FRLC="$BIN/frlc"
elif [ -x "$BIN/frl.exe" ]; then
  FRL="$BIN/frl.exe"; FRLC="$BIN/frlc.exe"
else
  echo "未找到 release 构建（先 cargo build --release --all）: $BIN" >&2
  exit 2
fi

OUT="${OUT_DIR:-$ROOT/tests/perf/out}"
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
metric() { v1_body "$ADMIN_BASE/v1/metrics" | tr -d '\r' | awk -v key="$1" '$1==key {print $2}'; }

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
# 探针 /v1/healthz 与指标 /v1/metrics 只认 Bearer 令牌：CLI 现场建一条（明文只打印一次）
. "$ROOT/tests/e2e/lib/admin.sh"
API_TOKEN=$(create_api_token perf-probe health:read metrics:read)
[ -n "$API_TOKEN" ] || die "创建 API 令牌失败"
"$FRL" --config frl.toml echo --listen "127.0.0.1:$PORT_ECHO" >"$LOGS/echo-tcp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml echo --udp --listen "127.0.0.1:$PORT_ECHO_UDP" >"$LOGS/echo-udp.log" 2>&1 &
PIDS+=($!)
"$FRL" --config frl.toml server >"$LOGS/server.log" 2>&1 &
SERVER_PID=$!
PIDS+=("$SERVER_PID")

deadline=$((SECONDS + WAIT_SECS))
until [ "$(v1_hit "$ADMIN_BASE/v1/healthz")" = "200" ]; do
  [ "$SECONDS" -lt "$deadline" ] || die "服务端未在 ${WAIT_SECS}s 内就绪"
  sleep 0.3
done

step "建客户端与 TCP/UDP 隧道"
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

# ── 先算单客户端 TCP 大流中位（扩展性场景的倍数基准）──────────────
TP_MED=$(median "${TP_MIB[@]}")

# ── 场景 4（可选）：多客户端扩展性 ─────────────────────────────────
SCALE_ROWS=""
SCALE_JSON="[]"
if [ -n "$SCALE_CLIENTS" ]; then
  max_n=0
  for n in $SCALE_CLIENTS; do
    case "$n" in ''|*[!0-9]*|0) die "SCALE_CLIENTS 含非法档位：$n（应为正整数，如 \"2 4\"）" ;; esac
    if [ "$n" -gt "$max_n" ]; then max_n=$n; fi
  done
  step "多客户端扩展性：档位 [${SCALE_CLIENTS}]，每客户端 ${TP_BYTES}B × ${TP_CONNS} 连接 × ${ROUNDS} 轮"
  declare -a scale_ports scale_pids scale_invites
  for i in $(seq 1 "$max_n"); do
    scale_invites[i]=$(create_client "perf-s$i") || die "建扩展性客户端 perf-s$i 失败"
    tmp_port=$((PORT_SCALE_BASE + i - 1))
    create_tunnel "perf-s$i" "scale-$i" tcp "127.0.0.1:$PORT_ECHO" "$tmp_port" | grep -q '"id"' \
      || die "创建扩展性隧道 scale-$i 失败"
    scale_ports[i]=$tmp_port
  done
  for i in $(seq 1 "$max_n"); do
    "$FRLC" --token "${scale_invites[$i]}" --server "127.0.0.1:$PORT_CARRIER" \
      >"$LOGS/scale-client-$i.log" 2>&1 &
    scale_pids[i]=$!
    PIDS+=("${scale_pids[i]}")
  done
  scale_online=$((1 + max_n))
  deadline=$((SECONDS + WAIT_SECS))
  until [ "$(metric frl_clients_online)" = "$scale_online" ]; do
    [ "$SECONDS" -lt "$deadline" ] || die "扩展性客户端未在 ${WAIT_SECS}s 内全部上线（期望 ${scale_online}）"
    sleep 0.3
  done
  for i in $(seq 1 "$max_n"); do
    wait_client_tunnels "$LOGS/scale-client-$i.log" 1 || die "扩展性客户端 perf-s$i 未应用隧道表"
  done

  SCALE_JSON=""
  for n in $SCALE_CLIENTS; do
    agg=(); sec=(); scpu=(); ccpu=()
    for r in $(seq 1 "$ROUNDS"); do
      s0=$(proc_ticks "$SERVER_PID")
      c0=0
      for i in $(seq 1 "$n"); do
        t=$(proc_ticks "${scale_pids[$i]}"); [ -n "$t" ] || t=0
        c0=$((c0 + t))
      done
      t0=$(date +%s.%N)
      bpid=()
      for i in $(seq 1 "$n"); do
        "$FRL" --config frl.toml bench --addr "127.0.0.1:${scale_ports[$i]}" \
          --bytes "$TP_BYTES" --conns "$TP_CONNS" >"$LOGS/scale-$n-$r-c$i.log" 2>&1 &
        bpid[i]=$!
      done
      ok=1
      for i in $(seq 1 "$n"); do
        if ! wait "${bpid[$i]}"; then
          cat "$LOGS/scale-$n-$r-c$i.log" >&2; ok=0
        elif ! grep -q '校验一致' "$LOGS/scale-$n-$r-c$i.log"; then
          cat "$LOGS/scale-$n-$r-c$i.log" >&2; ok=0
        fi
      done
      t1=$(date +%s.%N)
      [ "$ok" -eq 1 ] || die "多客户端扩展性（${n} 客户端）第 $r 轮失败"
      secs=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')
      mib=$(awk -v n="$n" -v bytes="$TP_BYTES" -v conns="$TP_CONNS" -v s="$secs" 'BEGIN { printf "%.1f", (n * conns * bytes / 1048576) / s }')
      s1=$(proc_ticks "$SERVER_PID")
      c1=0
      for i in $(seq 1 "$n"); do
        t=$(proc_ticks "${scale_pids[$i]}"); [ -n "$t" ] || t=0
        c1=$((c1 + t))
      done
      agg+=("$mib"); sec+=("$secs")
      scpu+=("$(cpu_secs "$s0" "$s1")")
      ccpu+=("$(cpu_secs "$c0" "$c1")")
      echo "  ${n} 客户端 第 $r 轮：合计 ${mib} MiB/s（${secs}s）"
    done
    amed=$(median "${agg[@]}")
    spmed=$(median "${scpu[@]}")
    cpmed=$(median "${ccpu[@]}")
    ratio_num=$(awk -v a="$amed" -v b="$TP_MED" 'BEGIN { if (b > 0) printf "%.2f", a / b; else print "0.00" }')
    SCALE_ROWS+="| ${n} | ${amed} MiB/s | ${ratio_num}x | ${sec[*]} | ${spmed} | ${cpmed} | ${agg[*]} MiB/s |"$'\n'
    [ -z "$SCALE_JSON" ] || SCALE_JSON+=","$'\n'
    SCALE_JSON+="    {\"clients\": ${n}, \"bytes_per_client\": ${TP_BYTES}, \"conns_per_client\": ${TP_CONNS}, \"mib_per_s_samples\": [$(printf '"%s",' "${agg[@]}" | sed 's/,$//')], \"seconds_samples\": [$(printf '%s,' "${sec[@]}" | sed 's/,$//')], \"aggregate_mib_per_s_median\": ${amed}, \"ratio_to_single_client\": ${ratio_num}, \"server_cpu_secs_median\": ${spmed}, \"clients_cpu_secs_median\": ${cpmed}}"
  done
  SCALE_JSON="["$'\n'"${SCALE_JSON}"$'\n'"  ]"
fi

# ── 汇总 ─────────────────────────────────────────────────────────
# （TP_MED 已在扩展性场景前算出）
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

if [ -n "$SCALE_ROWS" ]; then
  cat >> "$OUT/summary.md" <<EOF

### 多客户端扩展性（可选场景：每客户端 TCP 大流 ${TP_BYTES}B × ${TP_CONNS} 连接，${ROUNDS} 轮取中位）

| 客户端数 | 合计吞吐（中位） | 相对单客户端 | 耗时样本 (s) | 服务端 CPU (s) | 客户端合计 CPU (s) | 原始样本 |
| --- | --- | --- | --- | --- | --- | --- |
${SCALE_ROWS}- 相对单客户端 = 该档合计吞吐中位 ÷ 同次运行的单客户端 TCP 大流中位（${TP_MED} MiB/s）。
- 服务端、frlc 客户端与 bench 压测进程同机运行、共享 4 vCPU，超过 CPU 总量后合计吞吐不再线性增长。
- 合计吞吐 = 各客户端 bench 字节总数 ÷ 并发墙钟；客户端合计 CPU 只统计 frlc 进程，不含 bench 进程。
EOF
fi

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
  "client_rss_kib": "${CLIENT_RSS}",
  "scalability": ${SCALE_JSON}
}
EOF

step "完成：结果在 ${OUT}/summary.md 与 ${OUT}/result.json"
cat "$OUT/summary.md"
