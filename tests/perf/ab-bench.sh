#!/usr/bin/env bash
# 同机 A/B：在两套 release 二进制（基线 A / 候选 B）之间交替跑 perf-ci.sh，对比吞吐与
# 单位 CPU 成本。共享 runner 的波动会掩盖个位数收益（见 docs/performance-and-stability.md
# §2.1），性能改动验收用本脚本在同一台机器上跑。
#
# 用法：
#   bash tests/perf/ab-bench.sh <A_BIN_DIR> [B_BIN_DIR]
#   或 A_BIN=... B_BIN=... bash tests/perf/ab-bench.sh
#   B_BIN 默认 target/release；A_BIN 可以是另一份构建目录（如 git worktree 的
#   `cargo build --release --all --target-dir target-ab-base` 产物 target-ab-base/release）。
#
# 环境变量：
#   AB_ROUNDS  交替轮数（每轮 A、B 各整跑一次 perf-ci.sh；默认 3）
#   AB_OUT     结果目录（默认 tests/perf/out/ab-<UTC 时间戳>）
#
# 口径：完全沿用 perf-ci.sh（release / wss / 单客户端 / 三场景 3 轮取中位，参数见该脚本
# 顶部常量），不跑多客户端扩展性场景。每套二进制各自独立拉起并清理服务端/客户端；
# 第 1/3/5… 轮先 A 后 B，第 2/4/6… 轮先 B 后 A，抵消时间漂移。
#
# 输出：AB_OUT/summary.md（A/B 中位对比 + 单位成本变化），逐轮原始结果在
# AB_OUT/<tag>-<round>/（result.json / summary.md / logs），运行日志同名 .log。
#
# 注意：与 perf-ci.sh 共用固定端口（18124/18180/10112/10113/19112/19113），
# 跑之前先停掉其它占用这些端口的进程；本机需有 linux 风格的 bash/awk/curl。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
A_BIN=${1:-${A_BIN:-}}
B_BIN=${2:-${B_BIN:-$ROOT/target/release}}
AB_ROUNDS=${AB_ROUNDS:-3}
AB_OUT=${AB_OUT:-$ROOT/tests/perf/out/ab-$(date -u +%Y%m%dT%H%M%SZ)}

die() { echo "FAIL: $*" >&2; exit 1; }

[ -n "$A_BIN" ] || die "用法：bash tests/perf/ab-bench.sh <A_BIN_DIR> [B_BIN_DIR]（或设 A_BIN / B_BIN）"
case "$AB_ROUNDS" in ''|*[!0-9]*|0) die "AB_ROUNDS 必须是正整数：$AB_ROUNDS" ;; esac

bin_ok() { [ -x "$1/frl" ] || [ -x "$1/frl.exe" ]; }
bin_ok "$A_BIN" || die "A 目录没有 release 二进制（frl/frlc）：$A_BIN"
bin_ok "$B_BIN" || die "B 目录没有 release 二进制（frl/frlc）：$B_BIN"

mkdir -p "$AB_OUT"
echo "A（基线）= $A_BIN"
echo "B（候选）= $B_BIN"
echo "交替轮数  = $AB_ROUNDS"
echo "输出目录  = $AB_OUT"

run_one() { # tag round
  local tag=$1 round=$2 dir="$AB_OUT/$1-$2" bin
  if [ "$tag" = A ]; then bin=$A_BIN; else bin=$B_BIN; fi
  rm -rf "$dir"
  if ! BIN_DIR="$bin" OUT_DIR="$dir" SCALE_CLIENTS="" bash "$ROOT/tests/perf/perf-ci.sh" \
      >"$AB_OUT/$tag-$round.log" 2>&1; then
    tail -n 40 "$AB_OUT/$tag-$round.log" >&2 || true
    die "$tag 第 $round 轮失败（日志：$AB_OUT/$tag-$round.log）"
  fi
  echo "  $tag 第 $round 轮完成"
}

for r in $(seq 1 "$AB_ROUNDS"); do
  if [ $((r % 2)) -eq 1 ]; then order="A B"; else order="B A"; fi
  for tag in $order; do
    run_one "$tag" "$r"
    sleep 1
  done
done

# 从 result.json 的场景块里取一个标量字段（key 不含引号，如 mib_per_s_median）
jget() { # file scenario key
  awk -v sc="\"$2\": {" -v key="\"$3\":" '
    index($0, sc) { inb = 1; next }
    inb && /^    }/ { exit }
    inb && (p = index($0, key)) > 0 {
      rest = substr($0, p + length(key))
      sub(/^[ \t]*/, "", rest)
      sub(/[,}].*/, "", rest)
      gsub(/"/, "", rest)
      print rest
      exit
    }
  ' "$1"
}

median() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END { if (NR % 2) print a[(NR + 1) / 2]; else printf "%.2f", (a[NR / 2] + a[NR / 2 + 1]) / 2 }'; }
pct() { awk -v a="$1" -v b="$2" 'BEGIN { if (a > 0) printf "%+.1f%%", (b - a) / a * 100; else print "n/a" }'; }

declare -a TP_MIB_A TP_MIB_B TP_CPM_A TP_CPM_B SC_MIB_A SC_MIB_B SC_MS_A SC_MS_B UDP_US_A UDP_US_B UDP_PPS_A UDP_PPS_B
VER_A=""; VER_B=""

for r in $(seq 1 "$AB_ROUNDS"); do
  for tag in A B; do
    f="$AB_OUT/$tag-$r/result.json"
    [ -f "$f" ] || die "缺少结果文件：$f"
    tp_mib=$(jget "$f" tcp_throughput mib_per_s_median)
    tp_bytes=$(jget "$f" tcp_throughput bytes)
    tp_conns=$(jget "$f" tcp_throughput conns)
    tp_scpu=$(jget "$f" tcp_throughput server_cpu_secs_median)
    tp_ccpu=$(jget "$f" tcp_throughput client_cpu_secs_median)
    sc_mib=$(jget "$f" tcp_short mib_per_s_median)
    sc_conns=$(jget "$f" tcp_short conns)
    sc_scpu=$(jget "$f" tcp_short server_cpu_secs_median)
    sc_ccpu=$(jget "$f" tcp_short client_cpu_secs_median)
    udp_pps=$(jget "$f" udp_echo pps_median)
    udp_count=$(jget "$f" udp_echo count)
    udp_sessions=$(jget "$f" udp_echo sessions)
    udp_scpu=$(jget "$f" udp_echo server_cpu_secs_median)
    udp_ccpu=$(jget "$f" udp_echo client_cpu_secs_median)
    ver=$(sed -n 's/^  "version": "\([^"]*\)",.*/\1/p' "$f" | head -1)
    # 单位 CPU 成本：大流 ms/MiB payload；短连接 ms/连接；UDP µs/往返
    tp_cpm=$(awk -v s="$tp_scpu" -v c="$tp_ccpu" -v n="$tp_conns" -v b="$tp_bytes" \
      'BEGIN { mib = n * b / 1048576; if (mib > 0) printf "%.3f", (s + c) / mib * 1000; else print "0" }')
    sc_ms=$(awk -v s="$sc_scpu" -v c="$sc_ccpu" -v n="$sc_conns" \
      'BEGIN { if (n > 0) printf "%.4f", (s + c) / n * 1000; else print "0" }')
    udp_us=$(awk -v s="$udp_scpu" -v c="$udp_ccpu" -v n="$udp_count" -v k="$udp_sessions" \
      'BEGIN { rt = n * k; if (rt > 0) printf "%.1f", (s + c) / rt * 1000000; else print "0" }')
    if [ "$tag" = A ]; then
      TP_MIB_A+=("$tp_mib"); TP_CPM_A+=("$tp_cpm")
      SC_MIB_A+=("$sc_mib"); SC_MS_A+=("$sc_ms")
      UDP_US_A+=("$udp_us"); UDP_PPS_A+=("$udp_pps")
      [ -n "$VER_A" ] || VER_A=$ver
    else
      TP_MIB_B+=("$tp_mib"); TP_CPM_B+=("$tp_cpm")
      SC_MIB_B+=("$sc_mib"); SC_MS_B+=("$sc_ms")
      UDP_US_B+=("$udp_us"); UDP_PPS_B+=("$udp_pps")
      [ -n "$VER_B" ] || VER_B=$ver
    fi
  done
done

med() { median "$@"; }
row() { # 名称 单位 A值 B值 越高越好?(1/0)
  local name=$1 unit=$2 a=$3 b=$4 higher=$5 delta verdict
  delta=$(pct "$a" "$b")
  verdict=$(awk -v a="$a" -v b="$b" -v h="$higher" \
    'BEGIN { if (a == 0 || b == 0) { print "—"; exit }
      d = (b - a) / a;
      if (d > 0.03) print (h ? "B 更好" : "B 更差");
      else if (d < -0.03) print (h ? "B 更差" : "B 更好");
      else print "持平"; }')
  printf '| %s | %s | %s | %s | %s | %s |\n' "$name" "$unit" "$a" "$b" "$delta" "$verdict"
}

SUMMARY="$AB_OUT/summary.md"
{
  echo "## 同机 A/B（perf-ci.sh 口径，每套二进制 ${AB_ROUNDS} 组交替）"
  echo
  echo "- 时间（UTC）：$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "- 主机：$(uname -srm) · $(nproc 2>/dev/null || echo '?') vCPU"
  echo "- A（基线）：\`$A_BIN\` · ${VER_A:-unknown}"
  echo "- B（候选）：\`$B_BIN\` · ${VER_B:-unknown}"
  echo "- 变化 = (B − A) ÷ A，取自各自中位；仅同机对比，不作 CI 基线。"
  echo
  echo "| 指标 | 单位 | A 中位 | B 中位 | 变化 | 判读 |"
  echo "| --- | --- | --- | --- | --- | --- |"
  row "TCP 大流吞吐" "MiB/s" "$(med "${TP_MIB_A[@]}")" "$(med "${TP_MIB_B[@]}")" 1
  row "TCP 大流单位 CPU（越低越好）" "ms/MiB" "$(med "${TP_CPM_A[@]}")" "$(med "${TP_CPM_B[@]}")" 0
  row "TCP 短连接吞吐" "MiB/s" "$(med "${SC_MIB_A[@]}")" "$(med "${SC_MIB_B[@]}")" 1
  row "TCP 短连接单位 CPU（越低越好）" "ms/连接" "$(med "${SC_MS_A[@]}")" "$(med "${SC_MS_B[@]}")" 0
  row "UDP 回显吞吐" "pps" "$(med "${UDP_PPS_A[@]}")" "$(med "${UDP_PPS_B[@]}")" 1
  row "UDP 单位 CPU（越低越好）" "µs/往返" "$(med "${UDP_US_A[@]}")" "$(med "${UDP_US_B[@]}")" 0
  echo
  echo "- 单位 CPU = 服务端 CPU 秒 + 客户端 CPU 秒（不含 bench 压测进程），取自 result.json 中位。"
  echo "- 原始样本：A 大流 ${TP_CPM_A[*]} · 短连接 ${SC_MS_A[*]} · UDP ${UDP_US_A[*]} ms/ms/µs；B 大流 ${TP_CPM_B[*]} · 短连接 ${SC_MS_B[*]} · UDP ${UDP_US_B[*]}。"
  echo "- 逐轮目录：\`$AB_OUT/<A|B>-<轮>/result.json\`。"
} >"$SUMMARY"

cat "$SUMMARY"
