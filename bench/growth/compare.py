"""Judge the counts `ci.sh` writes: `compare.py <counts>`, lines `<base|head> <op> <keys> <n> <Ir>`.

A phase fails where the head retires more than 2 % more instructions a key than the base at either
size, or where its count a key grows by more than 10 % from n to 2n: the bound `analyse.py` uses,
which a log factor (about 5 % a doubling at these sizes) does not reach. Only a phase that retires
at least one instruction a key at 2n is held to either: a load that maps a blob and checks its
header costs the same at any n, and a few instructions more there do not grow with the keys.
"""

import sys

# Two runs of one commit can differ: std's `HashMap` seeds its hasher per process, so the probes of
# the double array's floors (and of the other phases that keep one) take a different number of
# instructions each run. Counted over every phase at 2^16 and 2^17 keys: 0.049 % at most, forty
# times under this bar.
OVER_BASE = 0.02
PER_DOUBLING = 0.10

counts: dict[tuple[str, str, str, int], int] = {}
with open(sys.argv[1], encoding="utf-8") as lines:
    for line in lines:
        side, op, keys, n, ins = line.split()
        counts[(side, op, keys, int(n))] = int(ins)

failed = []
print(
    f"{'op':16} {'keys':8} {'base/key n':>11} {'head/key n':>11} {'base/key 2n':>12} "
    f"{'head/key 2n':>12} {'vs base':>8} {'doubling':>9}"
)
for op, keys in sorted({(op, keys) for _, op, keys, _ in counts}):
    n, n2 = sorted({m for _, o, k, m in counts if (o, k) == (op, keys)})
    b1, h1 = (counts[(s, op, keys, n)] / n for s in ("base", "head"))
    b2, h2 = (counts[(s, op, keys, n2)] / n2 for s in ("base", "head"))
    over = max(h1 / b1, h2 / b2) - 1 if b1 and b2 else 0.0
    doubling = h2 / h1 - 1 if h1 else 0.0
    verdict = ""
    if h2 >= 1:
        if over > OVER_BASE:
            verdict += f" FAIL: +{100 * over:.2f} % a key over the base"
        if doubling > PER_DOUBLING:
            verdict += f" FAIL: +{100 * doubling:.2f} % a key from n to 2n"
    else:
        verdict = " (under one a key: not held)"
    if "FAIL" in verdict:
        failed.append(f"{op} {keys}")
    print(
        f"{op:16} {keys:8} {b1:11.2f} {h1:11.2f} {b2:12.2f} {h2:12.2f} {100 * over:+7.2f}% "
        f"{100 * doubling:+8.2f}%{verdict}"
    )
if failed:
    sys.exit(f"{len(failed)} phase(s) failed: {', '.join(failed)}")
