r"""Byte-level token vocabularies: ``bytes`` keys, UTF-8 or not, mapped to dense ids.

A byte-level BPE tokenizer keeps its vocabulary as ``bytes -> rank``: the 256 single bytes, then
every merge in the order it was learned. Many merged tokens are not UTF-8 on their own -- the
first two bytes of a three-byte character, a lone continuation byte -- so no ``str`` can hold
them. ``CompactHashIndex`` and ``ClosedHashIndex`` hash a key without storing it and take
``bytes`` wherever they take ``str``; a ``str`` key is its UTF-8, so ``"t"`` and ``b"t"`` are one
key.

This example learns a small vocabulary from a synthetic corpus in several scripts, then

- maps each token to its rank through a ``CompactHashIndex`` and an array indexed by its id: the
  index gives a dense id, the array holds the value;
- encodes the corpus with the BPE merge loop over that map, and checks the tokens against the same
  loop over a ``dict``;
- counts the tokens the encoder produced through a ``ClosedHashIndex``: every one is a member, so
  the index needs no membership test, and the counts land in an array indexed by its id.

The merge loop asks for pairs that are not tokens, so the map it asks must reject a non-member:
``CompactHashIndex`` at 32 fingerprint bits takes a false hit at ``2 ** -32`` a probe, and a false
hit would merge a pair that is no token. The keyed indexes, which would answer exactly, take
``str`` keys only.

Run::

    python examples/byte_vocab.py [--words N] [--merges N]
"""

from __future__ import annotations

import argparse
import array
import itertools
import random
from collections import Counter
from collections.abc import Callable

from lexindex import ClosedHashIndex, CompactHashIndex

WORDS = ["the", "naïve", "café", "über", "中文", "汉字", "日本語", "😀", "data", "token", "ß"]


def corpus(words: int, seed: int = 7) -> bytes:
    rng = random.Random(seed)
    return " ".join(rng.choice(WORDS) for _ in range(words)).encode()


def merge_pair(parts: list[bytes], a: bytes, b: bytes) -> list[bytes]:
    out: list[bytes] = []
    i = 0
    while i < len(parts):
        if i + 1 < len(parts) and parts[i] == a and parts[i + 1] == b:
            out.append(a + b)
            i += 2
        else:
            out.append(parts[i])
            i += 1
    return out


def learn(data: bytes, merges: int) -> list[bytes]:
    """The 256 single bytes, then the most frequent adjacent pair, ``merges`` times; a token's
    rank is its position."""
    vocab = [bytes([b]) for b in range(256)]
    known = set(vocab)
    parts = [bytes([b]) for b in data]
    for _ in range(merges):
        pairs = Counter(itertools.pairwise(parts))
        if not pairs:
            break
        (a, b), _ = max(pairs.items(), key=lambda kv: (kv[1], kv[0]))
        if a + b not in known:
            known.add(a + b)
            vocab.append(a + b)
        parts = merge_pair(parts, a, b)
    return vocab


def encode(piece: bytes, rank: Callable[[bytes], int | None]) -> list[bytes]:
    """The BPE merge loop: merge the adjacent pair of lowest rank until no pair is a token."""
    parts = [piece[i : i + 1] for i in range(len(piece))]
    while len(parts) > 1:
        ranked = [
            (r, i)
            for i in range(len(parts) - 1)
            if (r := rank(parts[i] + parts[i + 1])) is not None
        ]
        if not ranked:
            break
        _, i = min(ranked)
        parts[i : i + 2] = [parts[i] + parts[i + 1]]
    return parts


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--words", type=int, default=1500)
    parser.add_argument("--merges", type=int, default=200)
    args = parser.parse_args()

    data = corpus(args.words)
    vocab = learn(data, args.merges)
    not_utf8 = 0
    for token in vocab:
        try:
            token.decode()
        except UnicodeDecodeError:
            not_utf8 += 1
    print(f"vocabulary: {len(vocab)} tokens, {not_utf8} of them not UTF-8")

    ranks = CompactHashIndex(vocab, fingerprint_bits=32)
    rank_of = array.array("I", bytes(4 * len(ranks)))
    for rank, token in enumerate(vocab):
        rank_of[ranks.id(token)] = rank
    assert ranks.id("t") == ranks.id(b"t")  # a str key is its UTF-8

    def by_index(pair: bytes) -> int | None:
        i = ranks.id(pair)
        return None if i is None else rank_of[i]

    reference = {token: rank for rank, token in enumerate(vocab)}
    pieces = data.split(b" ")
    tokens = [t for p in pieces for t in encode(p, by_index)]
    same = tokens == [t for p in pieces for t in encode(p, reference.get)]
    print(f"encoded {len(data)} bytes into {len(tokens)} tokens, the same as the dict: {same}")

    seen = ClosedHashIndex(vocab)
    counts = array.array("Q", bytes(8 * len(seen)))
    for i in seen.ids_of(tokens):
        counts[i] += 1
    top = max(range(len(vocab)), key=lambda r: counts[seen.id(vocab[r])])
    print(f"most frequent token: {vocab[top]!r}, {counts[seen.id(vocab[top])]} times")


if __name__ == "__main__":
    main()
