"""Render the published headline tables from the artifact they cite, and check they still match.

A generated table lives between two markers and is not written by hand:

    <!-- table: compare bench/results/compare-2026-09-19-arz-999e933.json columns=prefix,range -->
    | library | prefix | range | **bytes/key** | **ns/lookup** |
    ...
    <!-- /table -->

`--check` re-renders every marked block and reports the ones that differ; CI runs it, so a cell
edited by hand fails the build. `--write` rewrites them in place. The check also reads the caption
that follows a block, up to the next block: a table may only be captioned with the artifact it was
rendered from, which is the bug this script exists to make unrepeatable -- the 2.1.0 and 3.0.0
tables cited one commit while some of their cells came from another.

    uv run --no-sync python bench/tables.py --check
    uv run --no-sync python bench/tables.py --write

The kinds of table. A `compare` table is `bench/compare.py`'s: its numbers come from the artifact;
three things cannot, and are declared here rather than inferred: the display label of a row, the
wording of a membership cell that is neither yes nor no, and whether a library answers
common-prefix queries -- a capability `bench/compare.py` does not measure. A `frontier` table is a
research-frontier campaign's overview, with `view=hashed` its `HashedDictIndex` table, with
`view=chained` that table at the chained latency, with `view=search` its exact searches, or with
`corpus=` one corpus's table, rendered by
`bench/frontier/tables.py` itself, so the docs cannot drift from what the campaign printed. A
`marisa-floor` table is MARISA at its smallest against lexindex's smallest, as files and as mapped
loads. A `scoreboard` table is a frontier campaign's columns -- bytes a key, `id` under any
contract, an exact `id` with ids by rank, the build -- a corpus a row, lexindex's best against the
best from elsewhere and the verdict; `view=losses` is its lost rows, and `view=summary` one line a
column counting the corpora won, level and lost, so that no count of corpora is written by hand. A
`freshness` table names no artifact of its own: it is read off the page it sits on, one row
a section, from the dates in the artifact names the section cites and the releases in the changelog,
so that how old a section is cannot be claimed and then forgotten.

A count inside a sentence is rendered the same way, between two markers on one line:

    <!-- count: frontier bench/results/<artifact>.json on=front who=dict -->twelve<!-- /count -->

A `frontier` count is the corpora on which `who` is on the size-latency front (`on=front`), or is
the smallest (`on=size`) or the first built (`on=build`) of every structure the campaign times. A
`scoreboard` count is the corpora of a `column` with a `verdict`, or with `show=names` their names
and `show=range` their ratios. A `marisa-floor` count is the corpora on which lexindex's smallest,
or with `who=dict1024` its block-1024 dictionary, is smaller than MARISA at its smallest, as files
(`by=file`) or mapped (`by=mapped`); `show=margin` is the narrowest margin and its corpus.
"""

import argparse
import importlib.util
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILES = ("README.md", "docs/benchmarks.md", "docs/index.md")

OPEN = re.compile(r"^<!-- table: (?P<kind>[\w-]+) (?P<artifact>\S+)(?P<opts>[^>]*)-->$", re.M)
CLOSE = "<!-- /table -->"
COUNT = re.compile(
    r"<!-- count: (?P<kind>[\w-]+) (?P<artifact>\S+)(?P<opts>[^>]*)-->(?P<body>[^<\n]*)"
    r"<!-- /count -->"
)
# How far past a block the caption is looked for; a citation further away than this is prose.
CAPTION_LINES = 20
ARTIFACT_LINK = re.compile(r"bench/results/((?:compare|frontier|marisa-floor)-[\w.-]+\.json)")
DATED_ARTIFACT = re.compile(r"bench/results/([\w.-]+?-(\d{4}-\d{2}-\d{2})[\w.-]*\.[a-z]+)")
RELEASE = re.compile(r"^## \[(\d[^\]]*)\] — (\d{4}-\d{2}-\d{2})", re.M)
FRESHNESS_TITLE = "How old each section is"

# Loaded by path: its module name, `tables`, is this file's own.
_spec = importlib.util.spec_from_file_location("frontier_tables", ROOT / "bench/frontier/tables.py")
FRONTIER = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(FRONTIER)

# The artifact's `library` string -> how the published tables spell it. A row the map does not
# know is an error: a new competitor has to be named here before it can be published.
LABELS = {
    "lexindex ClosedHashIndex": "**lexindex `ClosedHashIndex`**",
    "lexindex CompactHashIndex (fp=4 bits)": "**lexindex `CompactHashIndex` (fp=4 bits)**",
    "lexindex CompactHashIndex (fp=1)": "**lexindex `CompactHashIndex` (fp=1)**",
    "lexindex CompactHashIndex (fp=2)": "**lexindex `CompactHashIndex` (fp=2)**",
    "lexindex DictIndex (512 per block)": "**lexindex `DictIndex` (512 per block)**",
    "lexindex DictIndex (256 per block, default)": (
        "**lexindex `DictIndex` (256 per block, default)**"
    ),
    "marisa-trie (4 tries, tiny cache)": "`marisa-trie` (4 tries, tiny cache — its smallest here)",
    "marisa-trie (default)": "`marisa-trie` (default)",
    "marisa-trie (huge cache)": "`marisa-trie` (huge cache)",
    "lexindex HashedDictIndex (fp=8)": "**lexindex `HashedDictIndex` (fp=8)**",
    "lexindex StringIndex": "**lexindex `StringIndex`**",
    "lexindex PerfectHashIndex": "lexindex `PerfectHashIndex`",
    "DAWG (dawg2)": "DAWG (`dawg2`)",
    "datrie": "`datrie`",
}
# Membership is three-valued in the published table and one bit in the artifact.
MEMBERSHIP = {
    "lexindex ClosedHashIndex": "none (closed vocabulary)",
    "lexindex CompactHashIndex (fp=4 bits)": "probabilistic",
    "lexindex CompactHashIndex (fp=1)": "probabilistic",
    "lexindex CompactHashIndex (fp=2)": "probabilistic",
    "lexindex HashedDictIndex (fp=8)": "probabilistic",
}
# Not measured by `bench/compare.py`: which libraries answer "the keys that are prefixes of this
# query" -- `common_prefix` here, `common_prefix_keys` in marisa, `prefixes` in dawg2 and datrie.
COMMON_PREFIX = {
    "lexindex StringIndex",
    "lexindex DictIndex (512 per block)",
    "lexindex DictIndex (256 per block, default)",
    "lexindex HashedDictIndex (fp=8)",
    "marisa-trie (4 tries, tiny cache)",
    "marisa-trie (default)",
    "marisa-trie (huge cache)",
    "DAWG (dawg2)",
    "datrie",
}
COLUMNS = {
    "prefix": ("prefix", lambda c, lib: c["prefix"]),
    "common_prefix": ("common prefix", lambda c, lib: lib in COMMON_PREFIX),
    "range": ("range", lambda c, lib: c["rangeq"]),
    "fuzzy": ("fuzzy", lambda c, lib: c["fuzzy"]),
    "reverse": ("reverse id→str", lambda c, lib: c["reverse"]),
    "exact": ("exact membership", lambda c, lib: c["exact"]),
    "mmap": ("zero-copy mmap", lambda c, lib: c["mmap"]),
}
YES, NO = "✅", "—"


def _cell(name: str, caps: dict, library: str) -> str:
    if name == "exact" and library in MEMBERSHIP:
        return MEMBERSHIP[library]
    return YES if COLUMNS[name][1](caps, library) else NO


def render_compare(artifact: dict, opts: dict[str, str]) -> str:
    """The size-and-capability table, sorted by bytes a key, with the builtin `dict` last."""
    columns = opts["columns"].split(",") if opts.get("columns") else []
    unknown = [c for c in columns if c not in COLUMNS]
    if unknown:
        raise ValueError(f"{unknown} are not columns")
    rows = sorted(artifact["cells"], key=lambda c: c["bytes_per_key"])
    unknown = [r["library"] for r in rows if r["library"] not in LABELS]
    if unknown:
        raise SystemExit(f"bench/tables.py: no published label for {unknown} — add it to LABELS")
    fastest = min(r["lookup_ns"]["min"] for r in rows)
    # Bold marks where lexindex leads on the size axis: smaller than the smallest thing it is
    # measured against. `StringIndex` and `PerfectHashIndex` buy their bytes back in capability.
    rivals = (r for r in rows if not r["library"].startswith("lexindex"))
    smallest_rival = min(r["bytes_per_key"] for r in rivals)
    head = ["library", *(COLUMNS[c][0] for c in columns), "**bytes/key**", "**ns/lookup**"]
    align = ["---", *(":---:" for _ in columns), "---:", "---:"]
    lines = ["| " + " | ".join(head) + " |", "|" + "|".join(align) + "|"]
    for row in rows:
        lib = row["library"]
        ns = row["lookup_ns"]["min"]
        bytes_per_key = f"{row['bytes_per_key']:.2f}"
        cells = [
            LABELS[lib],
            *(_cell(c, row["capabilities"], lib) for c in columns),
            f"**{bytes_per_key}**"
            if lib.startswith("lexindex") and row["bytes_per_key"] < smallest_rival
            else bytes_per_key,
            f"**{ns:.0f}**" if ns == fastest else f"{ns:.0f}",
        ]
        lines.append("| " + " | ".join(cells) + " |")
    dict_ns = artifact["builtin_dict_ns"]["min"]
    lines.append(
        "| builtin `dict` | "
        + " | ".join(NO if c != "exact" else YES for c in columns)
        + f" | — (in RAM only) | {dict_ns:.0f} |"
    )
    return "\n".join(lines)


def render_frontier(artifact: dict, opts: dict[str, str]) -> str:
    """A frontier campaign's overview, with `view=hashed` its `HashedDictIndex` table, with
    `view=chained` that table at the chained latency, with `view=search` its exact searches, or
    with `corpus=` that corpus's table."""
    corpora = FRONTIER.corpora_of(artifact)
    if opts.get("view") == "hashed":
        return FRONTIER.hashed(corpora)
    if opts.get("view") == "chained":
        return FRONTIER.chained(corpora)
    if opts.get("view") == "search":
        return FRONTIER.search(corpora)
    if "corpus" not in opts:
        return FRONTIER.overview(corpora)
    for corpus in corpora:
        if corpus["corpus"] == opts["corpus"]:
            return FRONTIER.corpus_table(corpus)
    raise ValueError(f"the artifact has no corpus `{opts['corpus']}`")


def render_floor(artifact: dict, opts: dict[str, str]) -> str:
    """MARISA at its smallest against lexindex's smallest, bytes a key: the files, then each file
    with the heap its mapped load keeps. The smaller of each pair is bold."""

    def size(nbytes: int, keys: int) -> str:
        # Two decimals round an fst on a dense id space to 0.00; under a hundredth, bytes.
        return f"{nbytes / keys:.2f}" if nbytes >= keys / 100 else f"{nbytes:,} B"

    def pair(ours: int, theirs: int, keys: int) -> tuple[str, str, str]:
        a, b = size(ours, keys), size(theirs, keys)
        value = 100 * (theirs - ours) / theirs
        # One decimal rounds `StringIndex`'s 301 bytes on `numeric` to +100.0 %, which reads as no
        # bytes at all; that margin gets three.
        margin = f"{value:+.{1 if value < 99.95 else 3}f} %"
        return (f"**{a}**", b, margin) if ours < theirs else (a, f"**{b}**", margin)

    lines = [
        "| corpus | lexindex, smallest | MARISA, smallest | margin "
        "| mapped: lexindex | mapped: MARISA | margin |",
        "|---|---|---|---:|---:|---:|---:|",
    ]
    for corpus in artifact["corpora"]:
        keys = corpus["keys"]
        ours = min(corpus["resident"]["lexindex"], key=lambda row: row["blob"])
        theirs = next(m for m in corpus["resident"]["marisa"] if "smallest_io" in m["roles"])
        a, b, filed = pair(ours["blob"], theirs["bytes_io"], keys)
        c, d, mapped = pair(
            ours["blob"] + ours["mmap_heap"], theirs["bytes_io"] + theirs["mmap_heap"], keys
        )
        lines.append(
            f"| `{corpus['corpus']}` | {a} ({ours['structure']}) "
            f"| {b} ({theirs['tries']} {'try' if theirs['tries'] == 1 else 'tries'}, "
            f"{theirs['cache']}) | {filed} "
            f"| {c} | {d} | {mapped} |"
        )
    return "\n".join(lines)


def _exact_search(structure: str) -> bool:
    """A search that answers a stranger exactly and numbers the keys by rank: not the hash sidecar,
    which takes membership on trust or on a fingerprint, nor the perfect hash, which numbers its
    slots."""
    return not structure.startswith(("lexindex HashedDict", "lexindex PerfectHash"))


# The scoreboard's columns: what each compares, the cell's field, its unit, which lexindex rows may
# answer it, and the words for a lower and a higher value. A row from elsewhere answers them all.
SCOREBOARD = {
    "size": ("bytes a key", "bytes_per_key", "", lambda s: True, ("smaller", "larger")),
    "id": ("`id`, any contract", "id_ns", " ns", lambda s: True, ("faster", "slower")),
    "exact": ("exact `id`, ids by rank", "id_ns", " ns", _exact_search, ("faster", "slower")),
    "build": ("build", "build_ms", " ms", lambda s: True, ("faster", "slower")),
}
# Within this share of the best from elsewhere, either way, a cell is level.
LEVEL = 0.03
TIMES, DASH = "\N{MULTIPLICATION SIGN}", "\N{EN DASH}"


def scoreboard(artifact: dict) -> list[dict]:
    """A cell for every column and corpus: the best row from elsewhere, lexindex's best, the ratio
    of the two and the verdict, in the campaign's corpus order."""
    cells = []
    corpora = FRONTIER.corpora_of(artifact)
    for column, (_, field, _, answers, _) in SCOREBOARD.items():
        for corpus in corpora:
            rows = [
                c
                for c in corpus["cells"]
                if FRONTIER.measured(c) and c["structure"] not in FRONTIER.REFERENCE
            ]
            ours = min(
                (
                    c
                    for c in rows
                    if c["structure"].startswith("lexindex ") and answers(c["structure"])
                ),
                key=lambda c: c[field],
            )
            theirs = min(
                (c for c in rows if not c["structure"].startswith("lexindex ")),
                key=lambda c: c[field],
            )
            ratio = ours[field] / theirs[field]
            verdict = "won" if ratio < 1 - LEVEL else "lost" if ratio > 1 + LEVEL else "level"
            cells.append(
                {
                    "column": column,
                    "corpus": corpus["corpus"],
                    "theirs": theirs,
                    "ours": ours,
                    "ratio": ratio,
                    "verdict": verdict,
                }
            )
    return cells


def _value(cell: dict, column: str) -> str:
    _, field, unit, *_ = SCOREBOARD[column]
    if column != "size":
        return f"{cell[field]:.0f}{unit}"
    # Under a hundredth of a byte a key, two figures read as an exponent: the whole blob instead.
    if cell[field] < 0.01:
        return f"{round(cell[field] * cell['keys']):,} B"
    return FRONTIER.size(cell[field])


def _ratio(ratio: float) -> str:
    return f"{ratio:.2f}{TIMES}" if ratio >= 0.01 else f"under 0.01{TIMES}"


def render_scoreboard(artifact: dict, opts: dict[str, str]) -> str:
    """lexindex's best against the best from elsewhere, a column and corpus a row; `view=losses`
    the rows lost, `view=summary` a sentence a column with the counts."""
    cells = scoreboard(artifact)
    if opts.get("view") == "summary":
        return _summary(cells)
    if opts.get("view") == "losses":
        cells = [c for c in cells if c["verdict"] == "lost"]
    elif "view" in opts:
        raise ValueError(f"a scoreboard has no view `{opts['view']}`")
    lines = [
        "| column | corpus | best from elsewhere | lexindex's best | ratio | verdict |",
        "|---|---|---|---|---:|---|",
    ]
    for c in cells:
        column = c["column"]
        lines.append(
            f"| {SCOREBOARD[column][0]} | `{c['corpus']}` "
            f"| {c['theirs']['structure']}, {_value(c['theirs'], column)} "
            f"| {c['ours']['structure'].removeprefix('lexindex ')}, {_value(c['ours'], column)} "
            f"| {_ratio(c['ratio'])} | {c['verdict']} |"
        )
    return "\n".join(lines)


def _summary(cells: list[dict]) -> str:
    """A sentence a column: on how many corpora lexindex's best wins, is level and loses."""
    sentences = []
    for column, (title, *_, (better, worse)) in SCOREBOARD.items():
        mine = [c for c in cells if c["column"] == column]
        parts = []
        for verdict, word in (
            ("won", better),
            ("level", f"within {LEVEL * 100:.0f} %"),
            ("lost", worse),
        ):
            these = [c for c in mine if c["verdict"] == verdict]
            if not these:
                continue
            if len(these) == len(mine):
                parts.append(f"{word} on all {len(these)}")
                continue
            names = ", ".join(f"`{c['corpus']}`" for c in these)
            part = f"{word} on {len(these)} ({names})"
            if verdict == "lost":
                low, high = min(c["ratio"] for c in these), max(c["ratio"] for c in these)
                part += (
                    f", by {_ratio(low)}" if low == high else f", by {low:.2f}{DASH}{_ratio(high)}"
                )
            parts.append(part)
        sentences.append(f"- **{title[0].upper()}{title[1:]}**: {'; '.join(parts)}.")
    return "\n".join(sentences)


NUMBER = (
    "none",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
)
# Which structures a frontier count asks about, by the campaign's structure names.
WHO = {
    "lexindex": lambda s: s.startswith("lexindex "),
    "dict": lambda s: s.startswith("lexindex Dict "),
    "string": lambda s: s == "lexindex StringIndex",
    "hashed-closed": lambda s: s == "lexindex HashedDict closed",
}
FIRST = {"size": "bytes_per_key", "build": "build_ms"}


def _option(opts: dict[str, str], name: str, choices, default: str | None = None) -> str:
    value = opts.get(name, default)
    if value not in choices:
        raise ValueError(f"`{name}={value}` is not one of {', '.join(sorted(choices))}")
    return value


def _count(n: int, total: int) -> str:
    return f"all {NUMBER[total]}" if n == total else NUMBER[n]


def _names(cells: list[dict]) -> str:
    # The campaign's corpus names carry their scale (`dna-1000000`, `pypi-full`); prose drops it.
    names = [f"`{c['corpus'].rsplit('-', 1)[0]}`" for c in cells]
    return names[0] if len(names) == 1 else f"{', '.join(names[:-1])} and {names[-1]}"


def count_frontier(artifact: dict, opts: dict[str, str]) -> str:
    who = WHO[_option(opts, "who", WHO)]
    on = _option(opts, "on", {"front", *FIRST})
    corpora = FRONTIER.corpora_of(artifact)
    hits = 0
    for corpus in corpora:
        if on == "front":
            hits += any(who(s) for s in FRONTIER.front(corpus["cells"]))
            continue
        rows = [
            c
            for c in corpus["cells"]
            if FRONTIER.measured(c) and c["structure"] not in FRONTIER.REFERENCE
        ]
        hits += who(min(rows, key=lambda c: c[FIRST[on]])["structure"])
    return _count(hits, len(corpora))


def count_scoreboard(artifact: dict, opts: dict[str, str]) -> str:
    column = _option(opts, "column", SCOREBOARD)
    verdict = _option(opts, "verdict", {"won", "level", "lost"})
    show = _option(opts, "show", {"n", "names", "range"}, "n")
    cells = [c for c in scoreboard(artifact) if c["column"] == column]
    these = [c for c in cells if c["verdict"] == verdict]
    if show == "n":
        return _count(len(these), len(cells))
    if show == "names":
        return _names(these)
    low, high = min(c["ratio"] for c in these), max(c["ratio"] for c in these)
    return _ratio(low) if low == high else f"{_ratio(low)} to {_ratio(high)}"


def count_floor(artifact: dict, opts: dict[str, str]) -> str:
    mapped = _option(opts, "by", {"file", "mapped"}) == "mapped"
    block = _option(opts, "who", {"lexindex", "dict1024"}, "lexindex") == "dict1024"
    show = _option(opts, "show", {"n", "margin"}, "n")
    margins = []
    for corpus in artifact["corpora"]:
        rows = [
            r
            for r in corpus["resident"]["lexindex"]
            if not block or r["structure"].startswith("Dict 1024")
        ]
        ours = min(rows, key=lambda row: row["blob"])
        theirs = next(m for m in corpus["resident"]["marisa"] if "smallest_io" in m["roles"])
        a = ours["blob"] + (ours["mmap_heap"] if mapped else 0)
        b = theirs["bytes_io"] + (theirs["mmap_heap"] if mapped else 0)
        margins.append(((b - a) / b, corpus))
    if show == "n":
        return _count(sum(m > 0 for m, _ in margins), len(margins))
    margin, corpus = min(margins, key=lambda m: m[0])
    return f"{100 * margin:.1f} % on {_names([corpus])}"


def _as_of(day: str, releases: list[tuple[str, str]]) -> str:
    """The release dated `day`, or main past the newest one before it; `releases` is newest first.

    A day between two releases measured code past the older one, and naming that release would
    credit it with work it does not hold.
    """
    for version, date in releases:
        if date == day:
            return version
        if date < day:
            return f"main after {version}"
    return "before the changelog"


def render_freshness(page: str) -> str:
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    releases = RELEASE.findall(changelog)
    lines = [
        "| section | artifacts cited | oldest | newest |",
        "|---|---:|---|---|",
    ]
    for section in re.split(r"^## ", page, flags=re.M)[1:]:
        title, _, body = section.partition("\n")
        if title == FRESHNESS_TITLE:
            continue
        days = {name: day for name, day in DATED_ARTIFACT.findall(body)}
        if not days:
            lines.append(f"| {title} | 0 | — | — |")
            continue
        old, new = min(days.values()), max(days.values())
        lines.append(
            f"| {title} | {len(days)} | {old} ({_as_of(old, releases)}) "
            f"| {new} ({_as_of(new, releases)}) |"
        )
    return "\n".join(lines)


RENDERERS = {
    "compare": render_compare,
    "frontier": render_frontier,
    "marisa-floor": render_floor,
    "scoreboard": render_scoreboard,
}
COUNTS = {
    "frontier": count_frontier,
    "scoreboard": count_scoreboard,
    "marisa-floor": count_floor,
}


def counts(name: str, text: str, write: bool) -> tuple[str, int]:
    """The page with every count re-rendered, and how many differed from what it said."""
    bad = 0

    def render(m: re.Match) -> str:
        nonlocal bad
        kind, artifact = m.group("kind"), m.group("artifact")
        if kind not in COUNTS:
            raise SystemExit(f"{name}: no renderer for a `{kind}` count")
        opts = dict(kv.split("=", 1) for kv in m.group("opts").split() if "=" in kv)
        data = json.loads((ROOT / artifact).read_text(encoding="utf-8"))
        try:
            want = COUNTS[kind](data, opts)
        except ValueError as e:
            raise SystemExit(f"{name}: {e}") from e
        if want != m.group("body"):
            bad += 1
            verb = "rewrote" if write else "says"
            print(f"{name}: {verb} `{m.group('body')}` where {artifact} gives `{want}`")
        whole, at = m.group(0), m.start()
        return whole[: m.start("body") - at] + want + whole[m.end("body") - at :]

    return COUNT.sub(render, text), bad


def blocks(text: str):
    """Every generated block: the opening marker's fields and the span its body occupies."""
    for m in OPEN.finditer(text):
        body_at = m.end() + 1
        end = text.find(CLOSE, body_at)
        if end == -1:
            raise SystemExit(f"bench/tables.py: `{m.group(0)}` is never closed")
        opts = dict(kv.split("=", 1) for kv in m.group("opts").split() if "=" in kv)
        yield m, body_at, end, opts


def caption_cites(text: str, after: int, artifact: str) -> str | None:
    """What the prose under a block cites, up to the next block, if it names an artifact at all."""
    tail = []
    for line in text[after:].splitlines()[:CAPTION_LINES]:
        # The next block's marker names its own artifact: a caption ends where that block starts.
        if OPEN.match(line):
            break
        tail.append(line)
    named = set(ARTIFACT_LINK.findall("\n".join(tail)))
    if not named:
        return "no artifact cited under the table"
    if named != {artifact}:
        return f"the caption cites {sorted(named)}, the table was rendered from {artifact}"
    return None


def process(write: bool) -> int:
    bad = 0
    for name in FILES:
        path = ROOT / name
        text = path.read_text(encoding="utf-8")
        out, moved = text, 0
        for m, body_at, end, opts in blocks(text):
            kind, artifact = m.group("kind"), m.group("artifact")
            if kind == "freshness":
                want = render_freshness(text) + "\n"
                have = text[body_at:end]
                if have != want:
                    bad += 1
                    if write:
                        out = out[: body_at + moved] + want + out[end + moved :]
                        moved += len(want) - len(have)
                        print(f"{name}: rewrote the freshness table")
                    else:
                        print(f"{name}: the freshness table does not match the page")
                        for line in _diff(have, want):
                            print(f"  {line}")
                continue
            if kind not in RENDERERS:
                raise SystemExit(f"{name}: no renderer for a `{kind}` table")
            data = json.loads((ROOT / artifact).read_text(encoding="utf-8"))
            try:
                want = RENDERERS[kind](data, opts) + "\n"
            except ValueError as e:
                raise SystemExit(f"{name}: {e}") from e
            have = text[body_at:end]
            why = caption_cites(text, end, Path(artifact).name)
            if why:
                print(f"{name}: {why}")
                bad += 1
            if have == want:
                continue
            bad += 1
            if write:
                out = out[: body_at + moved] + want + out[end + moved :]
                moved += len(want) - len(have)
                print(f"{name}: rewrote the {kind} table from {artifact}")
            else:
                print(f"{name}: the {kind} table does not match {artifact}")
                for line in _diff(have, want):
                    print(f"  {line}")
        out, wrong = counts(name, out, write)
        bad += wrong
        if write and out != text:
            path.write_text(out, encoding="utf-8")
    if bad and not write:
        print("\nRun `uv run --no-sync python bench/tables.py --write` after a new measurement.")
    return 1 if bad and not write else 0


def _diff(have: str, want: str) -> list[str]:
    import difflib

    return [
        line.rstrip()
        for line in difflib.unified_diff(
            have.splitlines(), want.splitlines(), "published", "rendered", n=0, lineterm=""
        )
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="fail if a table is out of date")
    mode.add_argument("--write", action="store_true", help="re-render every table in place")
    args = parser.parse_args()
    return process(write=args.write)


if __name__ == "__main__":
    sys.exit(main())
