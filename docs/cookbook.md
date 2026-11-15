# Cookbook

Complete recipes for the jobs lexindex is asked to do most often. Each one runs as it stands: the
Python ones need `lexindex` and NumPy, and the Arrow and DuckDB ones `pyarrow` and `duckdb` as
well; the Rust one is a whole crate.

## Worker processes that share one file

Build the index once and save it. Each worker maps the same file with `load_mmap`, so the pages
are read from disk once and shared through the page cache, however many workers there are, and a
worker opens the index without reading it. Sending the index to the workers instead (as an
argument, or a pickle) copies the whole blob into every one of them
([persistence](usage.md#persistence-and-zero-copy-loading)).

```python
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

from lexindex import DictIndex

index: DictIndex | None = None


def open_index(path: str) -> None:
    global index
    index = DictIndex.load_mmap(path)


def ids(words: list[str]) -> list[int | None]:
    return index.ids_of(words)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as d:
        path = str(Path(d, "words.bdx"))
        DictIndex(["apple", "banana", "cherry"]).save(path)
        with ProcessPoolExecutor(2, initializer=open_index, initargs=(path,)) as pool:
            assert list(pool.map(ids, [["banana"], ["cherry", "kiwi"]])) == [[1], [2, None]]
```

The `__main__` guard is what lets a worker start under `spawn` and `forkserver`, the default start
methods on macOS, Windows and, from Python 3.14, Linux. The file must not change while a worker
maps it. To publish a new version on Linux or macOS, write it beside the old one and `os.replace`
it into place: a worker that mapped the old file keeps reading the old file until it opens the new
one.

## Gazetteer matches as spaCy spans

A gazetteer is a list of names with a label each. Keep the labels in a list indexed by the id, take
the longest name at each position that starts and ends at a word boundary, and the result is a
list of `(start, end, label)` in characters:

```python
from lexindex import DoubleArrayIndex

gazetteer = {
    "New York": "GPE",
    "New York Times": "ORG",
    "LA": "GPE",
    "Lima": "GPE",
}
names = sorted(gazetteer)
lex = DoubleArrayIndex(names)
labels = [gazetteer[name] for name in names]  # row i is id i


def is_word(c: str) -> bool:
    return c.isalnum() or c == "_"


def entity_spans(text: str) -> list[tuple[int, int, str]]:
    longest: dict[int, tuple[int, int]] = {}
    for start, end, i in lex.occurrences(text):  # within a start, shortest first
        before = start == 0 or not is_word(text[start - 1])
        after = end == len(text) or not is_word(text[end])
        if before and after:
            longest[start] = (end, i)
    spans, free = [], 0
    for start in sorted(longest):
        if start >= free:
            end, i = longest[start]
            spans.append((start, end, labels[i]))
            free = end
    return spans


text = "The New York Times sent a reporter from New York to LA, not to Limassol."
found = [(text[s:e], label) for s, e, label in entity_spans(text)]
assert found == [("New York Times", "ORG"), ("New York", "GPE"), ("LA", "GPE")]
```

In 5.1, `lex.matches(text, word_boundary=True)` replaces the loop; its contract is on
[the Aho–Corasick page](from-aho-corasick.md#matches-in-51).

A spaCy `Doc`'s offsets are characters, as these are, so `doc.char_span(start, end, label=label)`
takes each triple as it is and returns `None` where a span does not start and end on a token
boundary; `doc.spans["gazetteer"]` holds the rest. Without spaCy, the same arithmetic over any
tokenizer's offsets gives token spans:

```python
import bisect
import re

text = "The New York Times sent a reporter from New York to LA, not to Limassol."
tokens = [(m.start(), m.end()) for m in re.finditer(r"\w+|[^\w\s]", text)]
starts = [s for s, _ in tokens]
ends = [e for _, e in tokens]


def token_span(start: int, end: int) -> tuple[int, int] | None:
    first = bisect.bisect_left(starts, start)
    last = bisect.bisect_left(ends, end)
    if first < len(starts) and starts[first] == start and last < len(ends) and ends[last] == end:
        return first, last + 1
    return None


assert token_span(4, 18) == (1, 4)  # "New York Times": tokens 1, 2 and 3
assert token_span(4, 6) is None  # "Ne" ends inside a token
```

## A global dictionary for Arrow and Parquet

Parquet's dictionary encoding is per column chunk: each file, and each row group in it, numbers its
own strings, so the same string has different numbers in two files. A `DictIndex` over every
distinct value gives one number for each string in every file, kept in a file of its own. The ids
are ranks, so the order of the ids is the order of the strings, and a prefix of the strings is a
range of the ids.

```python
import tempfile
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
from lexindex import DictIndex

with tempfile.TemporaryDirectory() as d:
    for n, cities in enumerate([["Oslo", "Lima", "Oslo"], ["Pune", "Lima", "Lisbon"]]):
        pq.write_table(pa.table({"city": cities}), Path(d, f"part-{n}.parquet"))
    parts = sorted(Path(d).glob("part-*.parquet"))

    # Pass 1: the distinct values of every file, then the dictionary.
    vocabulary: set[str] = set()
    for part in parts:
        vocabulary.update(pc.unique(pq.read_table(part, columns=["city"])["city"]).to_pylist())
    cities = DictIndex(vocabulary)
    cities.save(Path(d, "city.bdx"))

    # Pass 2: each file's strings to the global ids, straight from the Arrow buffers.
    for part in parts:
        column = pq.read_table(part, columns=["city"])["city"]
        ids = np.frombuffer(cities.ids_of_arrow(column), dtype=cities.ID_DTYPE)
        city_id = pa.array(ids).cast(pa.uint32())  # raises past 2**32 - 1, and on a missing id
        pq.write_table(pa.table({"city_id": city_id}), part.with_suffix(".ids.parquet"))

    # Back to strings: the keys in id order are an Arrow dictionary for the ids.
    keys = pa.array([key for key, _ in cities])
    ids = pq.read_table(Path(d, "part-1.ids.parquet"))["city_id"].combine_chunks()
    assert pa.DictionaryArray.from_arrays(ids, keys).dictionary_decode().to_pylist() == [
        "Pune",
        "Lima",
        "Lisbon",
    ]

    # A prefix is an id range: every row whose city starts with "Li".
    lo, hi = cities.prefix_id_range("Li")
    rows = pc.and_(pc.greater_equal(ids, lo), pc.less(ids, hi))
    assert pc.filter(ids, rows).to_pylist() == [cities["Lima"], cities["Lisbon"]]
```

`ids_of_arrow` reads the keys out of the column's buffers, with no Python string a key
([Arrow columns](usage.md#arrow-columns-without-a-python-string-per-key)). A vocabulary too large
to hold as a Python set builds from a file instead: one key a line, `lexindex build` streams it
([command line](usage.md#command-line)).

## A DuckDB function over Arrow

DuckDB calls a Python function with a whole Arrow column when it is registered with
`type="arrow"`, so the lookup runs once a batch, not once a row. A key the dictionary does not hold
comes back as `NULL`, which DuckDB accepts from a function registered with
`null_handling="special"`; a `NULL` name comes back as `NULL` too:

```python
import duckdb
import numpy as np
import pyarrow as pa
from lexindex import DictIndex

cities = DictIndex(["Lima", "Oslo", "Pune"])


def city_id(names: pa.Array) -> pa.Array:
    ids = np.frombuffer(cities.ids_of_arrow(names), dtype=cities.ID_DTYPE)
    return pa.array(ids, mask=ids == cities.MISSING_ID)


con = duckdb.connect()
con.create_function(
    "city_id", city_id, ["VARCHAR"], "UBIGINT", type="arrow", null_handling="special"
)
rows = con.sql(
    "SELECT name, city_id(name) FROM (VALUES ('Oslo'), ('Kyiv'), (NULL), ('Lima')) AS t(name)"
).fetchall()
assert rows == [("Oslo", 1), ("Kyiv", None), (None, None), ("Lima", 0)]
```

The ids of a `DictIndex` are `uint64` (`ID_DTYPE`); `PerfectHashIndex`, `CompactHashIndex` and
`ClosedHashIndex` give `uint32`, registered as `UINTEGER`.

## A dictionary compiled into a Rust binary

A program with no file to open — a single static binary, a WebAssembly module — can carry the blob
in its own image. A build script builds the index from a word list, and `include_bytes!` puts the
bytes into the binary:

```toml
# Cargo.toml
[dependencies]
lexindex = { version = "5", default-features = false }

[build-dependencies]
lexindex = { version = "5", default-features = false }
```

```rust
// build.rs
use std::{env, fs, path::Path};

fn main() {
    let words = fs::read_to_string("words.txt").expect("words.txt beside Cargo.toml");
    let index = lexindex::DictIndex::build(words.lines()).expect("a DictIndex over words.txt");
    let out = Path::new(&env::var_os("OUT_DIR").expect("set by cargo")).join("words.bdx");
    fs::write(out, index.to_bytes()).expect("words.bdx in OUT_DIR");
    println!("cargo::rerun-if-changed=words.txt");
}
```

```rust
// src/main.rs
use std::sync::LazyLock;

use lexindex::DictIndex;

static WORDS: LazyLock<DictIndex> = LazyLock::new(|| {
    DictIndex::from_bytes(include_bytes!(concat!(env!("OUT_DIR"), "/words.bdx")))
        .expect("the blob build.rs wrote, read by the same lexindex")
});

fn main() {
    // words.txt holds cherry, apple, banana
    assert_eq!(WORDS.id("banana"), Some(1));
    assert_eq!(WORDS.key(2).as_deref(), Some("cherry"));
    assert_eq!(WORDS.id("kiwi"), None);
}
```

Cargo resolves the build dependency and the normal one to the same lexindex, so the blob is read
by the version that wrote it. `from_bytes` copies the blob once, at the first lookup. With
`default-features = false` the crate builds for `wasm32-unknown-unknown`, and `DictIndex`,
`StringIndex` and `DoubleArrayIndex` are there; add `features = ["mph"]` for the four hash indexes.

## Choosing an index from the shell

The Python wheel carries the `lexindex` command, so `uvx` runs it without installing anything into
a project, and without a Rust toolchain:

```console
$ uvx lexindex plan words.txt --prefix
$ uvx lexindex build words.txt words.bdx --prefix
$ uvx lexindex inspect words.bdx
```

`plan` prices every index that answers the needs given (here `--prefix`) on your keys, smallest
first, and marks the rows no other row beats on both size and speed; its nanoseconds are a model,
not a measurement on your machine. `build` builds the winner and saves it; `inspect` reads what a
blob is from its header. The needs, the objectives and the other commands are in
[the command line](usage.md#command-line).
