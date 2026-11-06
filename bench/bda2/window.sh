#!/usr/bin/env bash
# The BDA2 prototype's quiet-window run: the frontier's protocol and its process discipline
# (bench/frontier/run.sh), on the corpora where XCDAT 15 leads lexindex's exact `id` at 1 M.
#
#   bench/bda2/window.sh                 # the six losing corpora, 3 rounds
#   bench/bda2/window.sh --all           # all thirteen
#   bench/bda2/window.sh --rounds 5 domains-1000000 pypi-full
#
# One process a structure and corpus, each after the machine has kept fewer than 1.0 CPUs busy
# for a second; even rounds run in the reverse order; the summary is the median cold `id_ns`.
# Every corpus runs, beside the prototype (`bda2` = 8-byte slots, inline suffixes up to 4 bytes;
# `bda2s7` = 7-byte slots; `bda2b` = no inline suffixes):
#   - XCDAT 15 through `xcdat_frontier` (the competitor's row, its own binary);
#   - `DoubleArrayIndex` through `bda2_frontier da` AND through `frontier_lex da`: the control row,
#     the same structure through both harnesses, which must agree with each other and with the
#     frontier's own `lexindex DoubleArray` cell;
#   - frontier_lex `routed128m8` and `string`, lexindex's fastest exact rows on these corpora.
# Output: local/bda2-window/<date>/{log,cells.tsv,summary.tsv} in the tree it runs from.
set -euo pipefail

# Overridable only to smoke-test the script on a busy machine; the log's header prints the value.
QUIET_CPUS=${QUIET_CPUS:-1.0}
SETTLE_SECONDS=1800
ADDRESS_SPACE_KB=28000000
LIMIT=1800

here=$(cd "$(dirname "$0")" && pwd)
root=$(git -C "$here" rev-parse --show-toplevel)
main=${LEXINDEX_MAIN:-$(dirname "$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)")}
frontier=${LEXINDEX_FRONTIER:-$main/local/frontier}
corpora=${LEXINDEX_CORPORA:-$main/local/corpora}
xcdat=$frontier/xcdat_frontier
target=${CARGO_TARGET_DIR:-/tmp/lexindex-bda2}
proto=$target/release/bda2_frontier
lex=$target/frontier_lex/release/frontier_lex

rounds=3
stems=(domains-1000000 idents-1000000 pypi-full titles-en-1000000 titles-zh-1000000 opaque-1000000)
named=()
while [ $# -gt 0 ]; do
  case "$1" in
    --all)
      stems=(words-full dna-1000000 domains-1000000 idents-1000000 numeric-1000000 opaque-1000000
        paths-1000000 pypi-full titles-en-1000000 titles-ru-1000000 titles-zh-1000000 urls-1000000
        uuid-1000000)
      ;;
    --rounds)
      rounds=${2:-}
      shift
      ;;
    -h | --help)
      sed -n '2,19p' "$0" | cut -c3-
      exit 0
      ;;
    -*)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
    *) named+=("$1") ;;
  esac
  shift
done
if [ ${#named[@]} -gt 0 ]; then
  stems=("${named[@]}")
fi

if ! bash "$HOME/.claude/scripts/bench-ready.sh"; then
  echo "refusing: bench-ready.sh says the machine is not fit; reboot, close the load, retry" >&2
  exit 1
fi
if [ ! -x "$xcdat" ]; then
  echo "refusing: $xcdat is missing; run bench/frontier/build.sh in $main" >&2
  exit 1
fi
for stem in "${stems[@]}"; do
  if [ ! -r "$corpora/$stem.txt" ]; then
    echo "refusing: no corpus file $corpora/$stem.txt" >&2
    exit 1
  fi
done
# Both harnesses as the frontier builds them: release, thin LTO, no target-cpu=native.
CARGO_TARGET_DIR=$target cargo build --release --locked --quiet --manifest-path "$here/Cargo.toml"
CARGO_TARGET_DIR=$target/frontier_lex cargo build --release --locked --quiet \
  --manifest-path "$root/bench/frontier/frontier_lex/Cargo.toml"

processes=("xcdat 15" "bda2 bda2" "bda2 bda2s7" "bda2 bda2b" "bda2 da" "lexindex da"
  "lexindex routed128m8" "lexindex string")

out=$main/local/bda2-window/$(date +%F-%H%M)
mkdir -p "$out"
log=$out/log
cells=$out/cells.tsv
ticks=$(getconf CLK_TCK)

busy_ticks() { awk '/^cpu / { print $2 + $3 + $4 + $7 + $8 + $9; exit }' /proc/stat; }

quiet() {
  local waited=0 before
  while :; do
    before=$(busy_ticks)
    sleep 1
    if awk -v d="$(($(busy_ticks) - before))" -v t="$ticks" -v c="$QUIET_CPUS" \
      'BEGIN { exit !(d / t < c) }'; then
      return
    fi
    waited=$((waited + 1))
    if [ "$waited" -ge "$SETTLE_SECONDS" ]; then
      echo "refusing: other work kept $QUIET_CPUS CPUs busy for $SETTLE_SECONDS s" >&2
      exit 1
    fi
  done
}

temps() { cat /sys/class/thermal/thermal_zone*/temp 2> /dev/null | awk '{ printf "%d ", $1 / 1000 }'; }

header() {
  echo "bda2 window"
  echo "date: $(date -Is)"
  echo "host: $(uname -n)"
  echo "commit: $(git -C "$root" rev-parse --short HEAD)$( [ -n "$(git -C "$root" status --porcelain --untracked-files=no)" ] && echo -dirty)"
  echo "kernel: $(uname -srm)"
  echo "uptime: $(uptime -p)"
  echo "governor: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2> /dev/null || echo unknown)"
  echo "transparent hugepages: $(cat /sys/kernel/mm/transparent_hugepage/enabled 2> /dev/null || echo unknown)"
  echo "temperatures at start (C): $(temps)"
  echo "DIMM layout: not read (needs root); 8 GiB channel A + 32 GiB channel B, flex mode"
  echo "rustc: $(rustc --version)"
  echo "compiler: $(c++ --version | head -1)"
  echo "rounds: $rounds, even rounds in the reverse order"
  echo "quiet before each process: under $QUIET_CPUS busy CPUs for 1 s"
}

run_one() {
  local stem=$1 label=$2 round=$3 file tool kind before status line
  file=$corpora/$stem.txt
  read -r tool kind <<< "$label"
  quiet
  echo "--- $stem | $label | round $round | load $(cut -d' ' -f1-3 /proc/loadavg)"
  before=$(busy_ticks)
  status=0
  case "$tool" in
    xcdat) line=$(timeout "$LIMIT" "$xcdat" "$file" "$kind" 2>&1) || status=$? ;;
    bda2) line=$(timeout "$LIMIT" "$proto" "$file" "$kind" 2>&1) || status=$? ;;
    lexindex) line=$(timeout "$LIMIT" "$lex" "$file" "$kind" 2>&1) || status=$? ;;
  esac
  echo "$line"
  echo "[busy $(($(busy_ticks) - before)) jiffies] [exit $status]"
  # The CSV line every driver prints: build_ms,size_mib,cold_ns.
  csv=$(grep -E '^[0-9.]+,[0-9.]+,[0-9.]+$' <<< "$line" | tail -1 || true)
  # The Rust drivers' three warm passes are independent lookups; xcdat_frontier's three passes are
  # chained (each query waits on the answer before it). Two columns, so neither reads as the other.
  warm=$(sed -n 's/.*then mean \([0-9.]*\) .*/\1/p' <<< "$line" | tail -1)
  chained=$(sed -n 's/^chained mean \([0-9.]*\) .*/\1/p' <<< "$line" | tail -1)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$stem" "$label" "$round" "${csv:-NA,NA,NA}" "${warm:-NA}" \
    "${chained:-NA}" "$status" >> "$cells"
}

reversed() {
  local i
  for ((i = $#; i > 0; i--)); do
    printf '%s\n' "${!i}"
  done
}

campaign() {
  local round stem label
  local -a stem_order process_order
  header
  ulimit -v "$ADDRESS_SPACE_KB"
  ulimit -c 0
  for ((round = 1; round <= rounds; round++)); do
    stem_order=("${stems[@]}")
    process_order=("${processes[@]}")
    if [ $((round % 2)) -eq 0 ]; then
      mapfile -t stem_order < <(reversed "${stems[@]}")
      mapfile -t process_order < <(reversed "${processes[@]}")
    fi
    for stem in "${stem_order[@]}"; do
      for label in "${process_order[@]}"; do
        run_one "$stem" "$label" "$round"
      done
    done
  done
  echo "temperatures at end (C): $(temps)"
  echo "campaign done $(date -Is), load $(cut -d' ' -f1-3 /proc/loadavg)"
}

campaign 2>&1 | tee "$log"
# Median cold id_ns (and its spread), median warm mean and median chained mean, a structure and
# corpus. A median over a column that holds NA is NA.
awk -F'\t' '
  { split($4, c, ","); key = $1 "\t" $2; n[key]++; cold[key, n[key]] = c[3]; warm[key, n[key]] = $5;
    chain[key, n[key]] = $6; bpk[key] = c[2] }
  function med(arr, key, m,   i, j, t, v) {
    for (i = 1; i <= m; i++) { v[i] = arr[key, i]; if (v[i] !~ /^[0-9.]+$/) return "NA" }
    for (i = 1; i <= m; i++) for (j = i + 1; j <= m; j++) if (v[j] + 0 < v[i] + 0) { t = v[i]; v[i] = v[j]; v[j] = t }
    return sprintf("%.1f", (m % 2) ? v[(m + 1) / 2] : (v[m / 2] + v[m / 2 + 1]) / 2)
  }
  END {
    print "corpus\tstructure\tcold_ns_median\tcold_min\tcold_max\twarm_mean_median\tchained_mean_median\tsize_MiB\trounds"
    for (key in n) {
      m = n[key]; lo = 1e18; hi = 0
      for (i = 1; i <= m; i++) { x = cold[key, i] + 0; if (x < lo) lo = x; if (x > hi) hi = x }
      printf "%s\t%s\t%.1f\t%.1f\t%s\t%s\t%s\t%d\n", key, med(cold, key, m), lo, hi, med(warm, key, m),
        med(chain, key, m), bpk[key], m
    }
  }' "$cells" | sort > "$out/summary.tsv"
column -t -s $'\t' "$out/summary.tsv"
echo "written: $out"
