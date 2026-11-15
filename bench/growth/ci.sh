#!/usr/bin/env bash
# ci.sh <base growth binary> <head growth binary> [n]: every build and load of `src/main.rs` on two
# generated key sets at n and 2n (default 2^16), counted by callgrind inside `measured` for both
# binaries; then compare.py judges the counts. Callgrind needs no PMU, so this runs on a hosted
# runner where count.sh cannot, and the process stays on one CPU, so every build runs on one thread
# and its count is exact.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
base=$1 head=$2 n=${3:-65536}
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
builds="string dict32 dict256 dict1024 da ph phblocked compact compactfile closed hashed overlay plan"
loads="string dict32 dict256 dict1024 da ph phblocked compact closed hashed"
mkdir -p "$work/blobs"

# count <binary> <op> <keys>: the instructions callgrind counts inside `measured`.
count() {
  if ! taskset -c 0 valgrind --tool=callgrind --toggle-collect='growth::measured*' \
    --callgrind-out-file="$work/cg.out" "$1" "$2" "$3" 0 "$work/blobs" > /dev/null 2> "$work/cg.log"; then
    cat "$work/cg.log" >&2
    return 1
  fi
  awk '/^totals:/ { print $2 }' "$work/cg.out"
}

for kind in paths alpha64; do
  python3 "$here/gen.py" "$kind" $((2 * n)) "$work/$kind-2n.txt"
  "$head" draw "$work/$kind-2n.txt" "$n" "$work/$kind-n.txt"
  for size in n 2n; do
    keys=$work/$kind-$size.txt
    m=$(wc -l < "$keys")
    for side in base head; do
      if [ "$side" = base ]; then bin=$base; else bin=$head; fi
      for op in ${GROWTH_BUILDS:-$builds}; do
        c=$(count "$bin" "$op" "$keys")
        echo "$side $op $kind $m $c"
      done
      for k in ${GROWTH_LOADS:-$loads}; do
        taskset -c 0 "$bin" "save-$k" "$keys" 0 "$work/blobs" > /dev/null
        c=$(count "$bin" "load-$k" "$keys")
        echo "$side load-$k $kind $m $c"
      done
      rm -f "$work/blobs/"*.blob
    done
  done
done | tee "$work/counts.txt"
python3 "$here/compare.py" "$work/counts.txt"
