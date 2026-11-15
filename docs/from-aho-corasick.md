# Coming from pyahocorasick or flashtext

Both packages find the entries of a fixed lexicon in running text: pyahocorasick with an
Aho–Corasick automaton written in C, flashtext with a trie of nested Python dicts. lexindex does the
same with `DoubleArrayIndex` (one load a character) and `StringIndex` (the same answers, smaller,
slower), and the lexicon is a file that any process maps. This page maps the calls, shows how to
keep the values the old structure held, and says where each one installs.

!!! note "Waiting for `matches()`"
    lexindex 5.0 reports every occurrence; the leftmost-longest, non-overlapping scan that
    `iter_long` and `extract_keywords` do is a few lines of Python over it today
    ([below](#the-longest-match-at-each-position-today)). A built-in `matches()` is planned for 5.1;
    [its contract](#matches-in-51) is written here, and this page gets its example when it ships.

## What changes

- **The lexicon is built once, from the whole list, and saved.** pyahocorasick adds words one at a
  time and then calls `make_automaton()`; flashtext adds keywords one at a time. lexindex takes the
  list, and the saved file loads in any process without a rebuild.
- **A match is `(start, end, id)` in characters, and `text[start:end]` is the key.** pyahocorasick's
  `iter` gives the index of the last character and the stored value; flashtext's
  `extract_keywords(..., span_info=True)` gives `(clean_name, start, end)`.
- **The id is the key's rank among the sorted keys** (the id `StringIndex` gives the same keys).
  Whatever the old structure stored per word goes into an array indexed by that id:
  [the payload recipe](#values-and-clean-names).
- **No case folding inside.** flashtext lowercases both the keywords and the text unless
  `case_sensitive=True`; with lexindex, fold the keys before the build and the text before the scan
  ([case](#case)).

## Calls

`lex` is a `DoubleArrayIndex`. "Not offered" means lexindex has no such call.

| operation | pyahocorasick | flashtext | lexindex |
|---|---|---|---|
| build | `a = Automaton(); a.add_word(word, value)` for each, then `a.make_automaton()` | `kp = KeywordProcessor(); kp.add_keyword(word, clean_name)` for each | `lex = DoubleArrayIndex(words)` |
| every occurrence, overlapping | `a.iter(text)`: `(end_index, value)` | not offered | `lex.occurrences(text)`: `[(start, end, id)]`, starts ascending, shortest first |
| the longest match at each position, not overlapping | `a.iter_long(text)` | `kp.extract_keywords(text, span_info=True)`, at word boundaries | today [a few lines over `occurrences`](#the-longest-match-at-each-position-today); 5.1: `matches(text)` |
| the same, only at word boundaries | not offered | the default, with `[A-Za-z0-9_]` as word characters | 5.1: `matches(text, word_boundary=True)`, any Unicode letter or digit, or `_` |
| keys that are prefixes of a string | `a.longest_prefix(s)` gives the length of the longest | not offered | `lex.common_prefix(s)`, `lex.longest_prefix(s)` |
| membership, a word's value | `word in a`, `a.get(word)` | `word in kp`, `kp.get_keyword(word)` | `word in lex`, `lex.id(word)`, then the array |
| replace matches in the text | not offered | `kp.replace_keywords(text)` | not offered: join the text around the spans |
| add or remove a word later | `a.add_word`, `a.remove_word`, then `make_automaton()` again | `kp.add_keyword`, `kp.remove_keyword` | not offered: rebuild |
| save, load | `a.save(path, serializer)`, `ahocorasick.load(path, deserializer)`; `pickle` | `pickle` | `lex.save(path)`, `DoubleArrayIndex.load(path)`, `DoubleArrayIndex.load_mmap(path)` |
| a key back from its id | `a.items()` holds the words | `kp.get_all_keywords()` | `text[start:end]`, or a `StringIndex` over the same keys: `key(id)` |

`StringIndex` answers `occurrences`, `common_prefix` and `longest_prefix` with the same ids, and
`key(id)` besides, in fewer bytes and more time a character
([measured on Chinese text](benchmarks.md#on-chinese-running-text-from-rust-and-from-python)).
`DoubleArrayIndex` holds at most 8 388 608 keys; `StringIndex` has no such limit.

## The longest match at each position, today

With 5.0, take the longest key at each start and skip past its end; a position with no key moves
one character on. That is what `iter_long` does, and what `matches()` will do in 5.1.

```python
from lexindex import DoubleArrayIndex

lex = DoubleArrayIndex(["new", "new york", "york", "yorkshire", "shire"])


def longest_matches(lex: DoubleArrayIndex, text: str) -> list[tuple[int, int, int]]:
    longest: dict[int, tuple[int, int]] = {}
    for start, end, i in lex.occurrences(text):  # within a start, shortest first
        longest[start] = (end, i)
    out, after = [], 0
    for start in sorted(longest):
        if start >= after:
            end, i = longest[start]
            out.append((start, end, i))
            after = end
    return out


text = "new york and yorkshire"
spans = longest_matches(lex, text)
assert [text[s:e] for s, e, _ in spans] == ["new york", "yorkshire"]
```

flashtext also wants a match to start and end at a word boundary. Keep, at each start, the
longest key whose both ends are at one:

```python
from lexindex import DoubleArrayIndex

lex = DoubleArrayIndex(["york", "new york", "or"])


def is_word(c: str) -> bool:
    return c.isalnum() or c == "_"


def longest_word_matches(lex: DoubleArrayIndex, text: str) -> list[tuple[int, int, int]]:
    def at_boundary(start: int, end: int) -> bool:
        before = start == 0 or not is_word(text[start - 1])
        after = end == len(text) or not is_word(text[end])
        return before and after

    longest: dict[int, tuple[int, int]] = {}
    for start, end, i in lex.occurrences(text):
        if at_boundary(start, end):
            longest[start] = (end, i)
    out, after = [], 0
    for start in sorted(longest):
        if start >= after:
            end, i = longest[start]
            out.append((start, end, i))
            after = end
    return out


text = "new york, not newyorker"
assert [text[s:e] for s, e, _ in longest_word_matches(lex, text)] == ["new york"]
```

Both loops cost one `occurrences` call and a pass over its answer, so a text that holds many
overlapping keys hands back a long list; `matches()` will not build it.

## `matches()` in 5.1

The contract fixed for the built-in, on `DoubleArrayIndex` and `StringIndex`:

- Python: `matches(text, *, word_boundary=False)` returns `[(start, end, id)]` with character
  offsets, as `occurrences` does. Rust: `for_each_match`, with byte offsets, as
  `for_each_occurrence`.
- At each start the longest key wins, the scan continues after its end, and a position with no key
  moves one character on.
- With `word_boundary=True` a match starts and ends at a non-word character or an edge of the text,
  and the longest key that does both wins. A word character is a Unicode letter or digit, or `_`.
  flashtext's are the 63 ASCII ones, so on text outside ASCII the two can disagree.
- No case folding: see [case](#case).
- The worst case is the length of the text times the length of the longest key.
- `DictIndex` does not offer it; it keeps `longest_prefix`.

## Values and clean names

pyahocorasick stores any Python object per word, flashtext a clean name. Keep them in an array
indexed by the id; the ids are ranks, so the sorted, deduplicated words line up with them:

```python
from lexindex import DoubleArrayIndex

clean = {
    "NYC": "New York City",
    "new york": "New York City",
    "big apple": "New York City",
    "LA": "Los Angeles",
}

words = sorted(clean)
lex = DoubleArrayIndex(words)
names = [clean[w] for w in words]  # row i is id i
assert all(lex.id(w) == i for i, w in enumerate(words))

text = "From NYC to LA"
assert [names[i] for _, _, i in lex.occurrences(text)] == ["New York City", "Los Angeles"]
```

The ids are byte-order ranks, which is what `sorted()` gives a list of `str` without a key
function. For more than one value a word, or values to map from a file, the two-array form of
[the trie page](from-tries.md#the-payload-recipe) applies unchanged.

## Case

lexindex compares bytes. To match without regard to case, fold the keys before the build and the
text before the scan, and find the original text through the offsets. `str.casefold()` can change a
text's length (`"ß".casefold()` is `"ss"`), so the offsets point into the folded text; where the
lengths differ, map them back character by character:

```python
from lexindex import DoubleArrayIndex

lex = DoubleArrayIndex(w.casefold() for w in ["Straße", "Berlin"])


def folded_with_origin(text: str) -> tuple[str, list[int]]:
    out, origin = [], []
    for at, c in enumerate(text):
        f = c.casefold()
        out.append(f)
        origin.extend([at] * len(f))
    origin.append(len(text))
    return "".join(out), origin


text = "STRASSE in BERLIN, Straße"
folded, origin = folded_with_origin(text)
found = [text[origin[s] : origin[e]] for s, e, _ in lex.occurrences(folded)]
assert found == ["STRASSE", "BERLIN", "Straße"]
```

## Sizes

Bytes a word for the same lexicon in each structure, every word mapped to an integer: the 479 823
words of `/usr/share/dict/words` and the 349 045 of jieba's `dict.txt`
([`matcher-sizes-2026-11-15-arz-13aeb8c.json`](https://github.com/ilgrad/lexindex/blob/main/bench/results/matcher-sizes-2026-11-15-arz-13aeb8c.json),
pyahocorasick 2.3.1, flashtext 2.7, `bench/matcher_sizes.py`):

| structure | what is counted | English words | jieba |
|---|---|---:|---:|
| lexindex `StringIndex` | the saved file | 5.95 | 8.95 |
| lexindex `DoubleArrayIndex` | the saved file | 24.41 | 15.62 |
| pyahocorasick `Automaton` | its own count, `get_stats()["total_size"]` | 119.62 | 57.08 |
| pyahocorasick `Automaton` | its pickle | 107.66 | 51.38 |
| pyahocorasick `Automaton` | the Python heap the build keeps | 131.58 | 62.79 |
| flashtext `KeywordProcessor`, `case_sensitive=True` | the Python heap the build keeps | 555.56 | 365.89 |

A lexindex file is mapped, not read: every process that opens it shares the one copy in the page
cache. pyahocorasick and flashtext hold the lexicon in each process's own heap; `ahocorasick.load`
and `pickle.load` read a saved one back into it.

Still to be timed, in the 5.1 measurement window: nanoseconds a character for `occurrences`,
the longest-match scan and `matches()` against pyahocorasick's `iter` and `iter_long` and
flashtext's `extract_keywords`, on English and on Chinese text, and the time to load each lexicon.

## Installing

What PyPI held on 2026-11-15, the latest release of each
([`pypi-wheels-2026-11-15.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/pypi-wheels-2026-11-15.txt)):

| package | release | wheels for | otherwise |
|---|---|---|---|
| lexindex | 5.0.0, 2026-11-06 | one `cp311-abi3` wheel for every CPython from 3.11 on; free-threaded 3.14t and 3.15t; Linux (glibc and musl) x86_64 and aarch64, macOS arm64 (and x86_64 for the `abi3` wheel), Windows x64 | the sdist, with a Rust toolchain |
| pyahocorasick | 2.3.1, 2026-04-27 | CPython 3.10–3.14, one wheel each, no free-threaded; Linux (glibc and musl) x86_64 and aarch64, macOS, Windows x64 | the sdist, with a C compiler |
| ahocorasick-rs | 1.0.3, 2025-10-08 | CPython 3.10–3.14 and 3.14t, one wheel each; Linux (glibc) x86_64 and aarch64, macOS, Windows x64 | the sdist, with a Rust toolchain |
| flashtext | 2.7, 2018-02-16 | none: pure Python | the sdist, which installs anywhere |

On CPython 3.15 none of the three has a wheel on that date; lexindex's `abi3` wheel installs there
as on any CPython from 3.11.
