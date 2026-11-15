"""Type stubs for lexindex."""

import os
from collections.abc import Callable, Iterable, Iterator, Sequence
from typing import ClassVar, Literal, TypedDict, TypeVar, final

from typing_extensions import Buffer

__all__ = [
    "BlobInfo",
    "ClosedHashIndex",
    "CompactHashIndex",
    "DictIndex",
    "DoubleArrayIndex",
    "Estimate",
    "HashedDictIndex",
    "Overlay",
    "OverlayInfo",
    "PerfectHashIndex",
    "Plan",
    "StringIndex",
    "Workload",
    "__version__",
    "inspect",
    "plan",
]

_T = TypeVar("_T")

__version__: str

@final
class StringIndex:
    """Ordered string<->id index (FST) with prefix / range / fuzzy / subsequence queries."""

    def __new__(cls, items: Iterable[str]) -> StringIndex: ...
    @staticmethod
    def from_sorted(items: Iterable[str]) -> StringIndex:
        """Build from keys already in ascending byte order, without materialising them.

        The constructor has to hold the whole corpus to sort it; this consumes the iterable lazily,
        so a generator over a large corpus never exists as a list. Adjacent duplicates are dropped
        exactly as the constructor drops them after sorting, and input that is not ascending raises
        `ValueError` rather than producing an index that answers wrongly.

        Keys composed from sorted parts are not themselves sorted unless the separator is below
        every byte that can follow a part: joining a sorted word list to itself with "." puts
        "'tween-decks.&c" before "'tween.ARU", because "-" is below ".".
        """

    @staticmethod
    def build_sorted_to_file(items: Iterable[str], path: str | os.PathLike[str]) -> int:
        """`from_sorted` streamed straight to `path`; returns the number of keys written.

        Neither the corpus nor the finished index has to fit in memory. If the iterable raises, the
        build is abandoned with `path` untouched.
        """

    @staticmethod
    def build_to_file(items: Iterable[str], path: str | os.PathLike[str]) -> int:
        """The constructor for a corpus that does not fit in memory, written straight to `path`.

        The keys are taken in one pass, in any order: every 256 MiB of them is sorted in memory and
        spilled as a run to a temporary directory beside `path`, and the runs are merged into the
        transducer, so neither the corpus nor the index is ever held whole. The file is exactly what
        the constructor followed by ``save`` would have written. Returns the number of distinct
        keys. If the iterable raises, the build is abandoned with `path` untouched.
        """

    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def id(self, key: str) -> int | None: ...
    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Dense id of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Dense id of ``key``, or ``default`` (``None`` unless given)."""

    def key(self, id: int) -> str | None: ...
    def ids_of(self, keys: Sequence[str]) -> list[int | None]: ...
    def ids_of_bytes(self, keys: Sequence[str]) -> bytes:
        """Batched ``id`` packed into a buffer instead of a list, for ``numpy`` / ``array`` callers.

        One 8-byte native-endian item per key, aligned with ``keys``, ``MISSING_ID`` where a
        key is absent. ``np.frombuffer(buf, dtype=index.ID_DTYPE)`` shares the memory rather than
        copying it; ``ids_of`` has to build one Python ``int`` per key, which is what this avoids.

        The ``bytes`` in the name is the output format, not the keys': keys here are ``str``.
        ``bytes`` keys are taken by every lookup of ``CompactHashIndex`` and ``ClosedHashIndex``,
        this method of theirs included.
        """

    def ids_into(self, keys: Sequence[str], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns instead of a fresh ``bytes``.

        ``out`` is any writable C-contiguous buffer of ``ID_DTYPE`` items --
        ``np.empty(len(keys), dtype=index.ID_DTYPE)`` is the usual one -- so a hot loop can reuse
        one array. The first ``len(keys)`` items are written; the rest are left as they were. A
        read-only, strided or mistyped buffer raises ``BufferError``; one shorter than ``keys``
        raises ``ValueError``. With no keys nothing is written and ``out`` need only be a
        writable buffer.
        """

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null comes
        back as ``MISSING_ID``."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint64 here); the width differs between
    the index types, so read it from the class rather than hardcoding one."""

    MISSING_ID: ClassVar[int]
    """The ``ids_of_bytes`` item standing for an absent key."""

    def keys_of(self, ids: Sequence[int]) -> list[str | None]: ...
    def prefix(self, prefix: str, limit: int | None = None) -> list[tuple[str, int]]: ...
    def common_prefix(self, query: str) -> list[tuple[str, int]]:
        """Every key that is a prefix of ``query``, shortest first -- the reverse of ``prefix``.

        The dictionary-matching query: given a vocabulary and a position in a sentence, the entries
        that start there. One walk down the transducer, whatever the index holds.
        """

    def occurrences(self, text: str) -> list[tuple[int, int, int]]:
        """Every key in ``text``, as ``(start, end, id)`` with ``text[start:end]`` the key.

        Starts ascend, and within a start the shortest key comes first. The whole-text form of
        ``common_prefix`` that a dictionary segmenter runs at every character: one call per text
        instead of one per character, which is where a loop over the characters spends its time.
        Offsets count characters. The empty key, if the index holds it, is not reported.
        """

    def matches(self, text: str, *, word_boundary: bool = False) -> list[tuple[int, int, int]]:
        """The keys found in ``text`` by a leftmost-longest scan, as ``(start, end, id)``.

        At each start the longest key wins, the scan goes on after its end, and a start where no
        key begins moves one character on. The matches do not overlap and come in text order;
        offsets count characters; the empty key is never one. With ``word_boundary=True`` a match
        must also begin and end beside a character that is not a word character (alphanumeric, or
        ``_``) or at an edge of the text, and the longest key that does both wins. No case is
        folded: ``casefold()`` the keys and the text alike to ignore case. The worst case is the
        text's length times the longest key's: a walk from each start, not an Aho-Corasick
        automaton.
        """

    def longest_prefix(self, query: str) -> tuple[str, int] | None:
        """The longest key that is a prefix of ``query``, or ``None`` -- the longest match."""

    def range(self, lo: str, hi: str, limit: int | None = None) -> list[tuple[str, int]]: ...
    def lower_bound(self, query: str) -> int: ...
    def range_count(self, lo: str, hi: str) -> int: ...
    def prefix_count(self, prefix: str) -> int: ...
    def prefix_id_range(self, prefix: str) -> tuple[int, int]: ...
    def successor(self, query: str) -> tuple[str, int] | None: ...
    def predecessor(self, query: str) -> tuple[str, int] | None: ...
    def fuzzy(
        self, query: str, max_distance: int, limit: int | None = None
    ) -> list[tuple[str, int]]: ...
    def subsequence(self, query: str, limit: int | None = None) -> list[tuple[str, int]]: ...
    def __iter__(self) -> Iterator[tuple[str, int]]: ...
    def iter_after(self, after: str) -> Iterator[tuple[str, int]]:
        """``iter(index)`` resumed after ``after``, which is excluded whether or not it is a key:
        hand back the last key a scan processed and get the rest, lazily."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> StringIndex: ...
    @staticmethod
    def from_untrusted_bytes(data: bytes) -> StringIndex:
        """Read a blob **someone else wrote**, validating it before any query reaches it.

        ``from_bytes`` documents the one exception to "arbitrary bytes raise ``ValueError``": the
        blob is an ``fst`` transducer whose node decoder is safe but not *total*, so bytes crafted
        to carry a matching checksum raise ``pyo3_runtime.PanicException`` instead. This loader
        checks the transducer as a graph -- values are ranks, keys are UTF-8, in time proportional
        to nodes rather than to keys -- and catches the panic, so a crafted blob raises
        ``ValueError`` like any other bad input.

        32x the cost of ``from_bytes`` (22.9 ms against 0.7 on 479 823 words): worth paying once for
        a stranger's blob, not for one of your own. The contained panic still prints through the
        process-wide hook before the ``ValueError`` is raised.
        """

    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> StringIndex: ...
    @staticmethod
    def load_untrusted(path: str | os.PathLike[str]) -> StringIndex:
        """``load`` for a file **someone else wrote**: ``from_untrusted_bytes`` over its bytes."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> StringIndex:
        """Memory-map the file and borrow the index from it — no read into RAM.

        The file must not be modified or truncated by any process while the index is alive: the
        bytes are borrowed, not copied, so a concurrent write is undefined behaviour rather than a
        stale answer (the Rust loader is ``unsafe fn``). Use ``load`` if the file may change.
        The payload checksum is skipped by design; ``load_mmap_verified`` adds it back.
        """
    @staticmethod
    def load_mmap_verified(path: str | os.PathLike[str]) -> StringIndex:
        """``load_mmap`` plus the checksum ``load`` makes: one pass over the mapping at load,
        pages still shared, nothing copied. Same obligation as ``load_mmap``.
        """
    @staticmethod
    def load_mmap_untrusted(path: str | os.PathLike[str]) -> StringIndex:
        """``load_mmap`` for a file someone else wrote and too large to copy: the validation of
        ``from_untrusted_bytes`` over the mapping. Same obligation as ``load_mmap``, weighing more
        here -- the validation trusts what it saw once -- so map a copy you own.
        """

@final
class PerfectHashIndex:
    """Minimal-perfect-hash dictionary: exact string->dense id, with reverse lookup.

    ``fingerprints=True`` stores one more byte per key, a fingerprint from a second hash kept next
    to the key's offset, so a lookup of an **absent** key stops after one cache miss instead of two
    (the key itself is never read, 255 times in 256). Members cost the same and get the same ids.
    For a workload that is mostly misses -- a stop list, a block list, a "seen before" check.

    ``sorted_ids=True`` numbers the keys in sorted order, as ``StringIndex`` does, with the rank
    stored beside each key; ``key(id)`` then reads a table from id to slot, which
    ``key_lookup=False`` leaves out (``key`` answers ``None``). ``hash_revision="own"`` keys the
    index on its own hash, cheaper on long keys. Any of the three writes a blob lexindex 5.2 and
    later read.
    """

    def __new__(
        cls,
        items: Iterable[str],
        *,
        fingerprints: bool = False,
        sorted_ids: bool = False,
        key_lookup: bool = True,
        hash_revision: Literal["shared", "own"] = "shared",
    ) -> PerfectHashIndex: ...
    @staticmethod
    def build_to_file(
        source: Callable[[], Iterable[str]],
        path: str | os.PathLike[str],
        *,
        fingerprints: bool = False,
        sorted_ids: bool = False,
        key_lookup: bool = True,
        hash_revision: Literal["shared", "own"] = "shared",
    ) -> int:
        """Build straight to ``path`` without ever holding the keys; returns the number written.

        ``source`` is a zero-argument callable returning an iterable of ``str`` and is **called
        twice** -- the keys are hashed first and can only be placed once the perfect hash exists --
        so pass ``lambda: open(path)``-style factories, never the iterable itself (``TypeError``).
        Keys must be distinct; a repeated key, or a second pass yielding different keys, raises
        ``ValueError`` with ``path`` untouched. An exception raised by the iterable propagates as
        itself, also with ``path`` untouched.

        An output whose key arena exceeds 32 MB is written through a spill file alongside it, so
        roughly 2.2x the output size must be free in the target directory until the build finishes.

        With ``sorted_ids=True`` the source must yield its keys in strictly increasing order of
        their UTF-8 bytes; a source out of order raises ``ValueError``.
        """
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def has_fingerprints(self) -> bool:
        """Whether the index was built with ``fingerprints=True``."""
    def has_sorted_ids(self) -> bool:
        """Whether the index was built with ``sorted_ids=True``: its ids are the keys' ranks."""
    def id(self, key: str) -> int | None: ...
    def id_unchecked(self, key: str) -> int: ...
    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Dense id of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Dense id of ``key``, or ``default`` (``None`` unless given)."""

    def key(self, id: int) -> str | None: ...
    def ids_of(self, keys: Sequence[str]) -> list[int | None]: ...
    def ids_of_bytes(self, keys: Sequence[str]) -> bytes:
        """Batched ``id`` packed into a buffer instead of a list, for ``numpy`` / ``array`` callers.

        One 4-byte native-endian item per key, aligned with ``keys``, ``MISSING_ID`` where a
        key is absent. ``np.frombuffer(buf, dtype=index.ID_DTYPE)`` shares the memory rather than
        copying it; ``ids_of`` has to build one Python ``int`` per key, which is what this avoids.

        The ``bytes`` in the name is the output format, not the keys': keys here are ``str``.
        ``bytes`` keys are taken by every lookup of ``CompactHashIndex`` and ``ClosedHashIndex``,
        this method of theirs included.
        """

    def ids_into(self, keys: Sequence[str], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns instead of a fresh ``bytes``.

        ``out`` is any writable C-contiguous buffer of ``ID_DTYPE`` items --
        ``np.empty(len(keys), dtype=index.ID_DTYPE)`` is the usual one -- so a hot loop can reuse
        one array. The first ``len(keys)`` items are written; the rest are left as they were. A
        read-only, strided or mistyped buffer raises ``BufferError``; one shorter than ``keys``
        raises ``ValueError``. With no keys nothing is written and ``out`` need only be a
        writable buffer.
        """

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null comes
        back as ``MISSING_ID``."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint32 here); the width differs between
    the index types, so read it from the class rather than hardcoding one."""

    MISSING_ID: ClassVar[int]
    """The ``ids_of_bytes`` item standing for an absent key."""

    def keys_of(self, ids: Sequence[int]) -> list[str | None]: ...
    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> PerfectHashIndex:
        """Reconstruct from a ``to_bytes`` blob.

        Every length the index will read is checked against the bytes present, so arbitrary input
        raises ``ValueError`` rather than misbehaving. A blob written before 1.0 is refused: its
        perfect hash came from a crate this version no longer links, so rebuild from the keys.
        """
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> PerfectHashIndex:
        """Load a file written by ``save``. Validated like ``from_bytes``."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> PerfectHashIndex:
        """Memory-map a file written by ``save`` and borrow it zero-copy.

        One obligation, and it is about the mapping rather than the bytes: the file must not be
        modified or truncated by any process while the index is alive (see
        ``StringIndex.load_mmap``). The header is validated as in ``from_bytes``; the payload
        checksum is skipped by design, and ``load_mmap_verified`` adds it back.
        """
    @staticmethod
    def load_mmap_verified(path: str | os.PathLike[str]) -> PerfectHashIndex:
        """``load_mmap`` plus the payload checksum ``load`` makes: one pass over the mapping at
        load, the bulk still borrowed. Same obligation as ``load_mmap``.
        """

@final
class CompactHashIndex:
    """Smallest string->dense id map that can reject a non-member: minimal perfect hash +
    per-key fingerprints.

    Membership is probabilistic (false-positive rate ``2 ** -fingerprint_bits``) and there is no
    reverse ``id -> key``. Use it when only ``string -> id`` is needed and size is paramount.

    A key is a ``str`` or ``bytes`` wherever one is taken: ``bytes`` are hashed as they are, UTF-8
    or not (byte-level tokens, digests), and a ``str`` as its UTF-8, so ``"中"`` and
    ``"中".encode()`` are one key.
    """

    def __new__(
        cls,
        items: Iterable[str | bytes],
        fingerprint_bytes: int | None = None,
        *,
        fingerprint_bits: int | None = None,
    ) -> CompactHashIndex: ...
    @staticmethod
    def build_to_file(
        items: Iterable[str | bytes],
        path: str | os.PathLike[str],
        fingerprint_bytes: int | None = None,
        *,
        fingerprint_bits: int | None = None,
    ) -> int:
        """The constructor for a corpus that does not fit in memory, written straight to ``path``.

        The keys, in any order, are hashed as they come and their 16-byte pairs sorted in runs
        that spill beside the output; the perfect hash is built from the merged runs a chunk at a
        time and the fingerprints written at their slots, so neither the corpus, its hashes nor
        the finished table is ever held whole. Byte for byte what the constructor and ``save``
        write. Returns the number of distinct keys written; an iterable that raises aborts the
        build with ``path`` untouched.
        """
    @property
    def fingerprint_bits(self) -> int: ...
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str | bytes, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def id(self, key: str | bytes) -> int | None: ...
    def id_unchecked(self, key: str | bytes) -> int: ...
    def contains(self, key: str | bytes) -> bool: ...
    def __getitem__(self, key: str | bytes, /) -> int:
        """Dense id of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str | bytes, default: _T | None = None) -> int | _T | None:
        """Dense id of ``key``, or ``default`` (``None`` unless given)."""

    def ids_of(self, keys: Sequence[str | bytes]) -> list[int | None]: ...
    def ids_of_bytes(self, keys: Sequence[str | bytes]) -> bytes:
        """Batched ``id`` packed into a buffer instead of a list, for ``numpy`` / ``array`` callers.

        One 4-byte native-endian item per key, aligned with ``keys``, ``MISSING_ID`` where a
        key is absent. ``np.frombuffer(buf, dtype=index.ID_DTYPE)`` shares the memory rather than
        copying it; ``ids_of`` has to build one Python ``int`` per key, which is what this avoids.

        The ``bytes`` in the name is the output format, not the keys': keys are ``str`` or
        ``bytes``, as every lookup of this index and of ``ClosedHashIndex`` takes them.
        """

    def ids_into(self, keys: Sequence[str | bytes], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns instead of a fresh ``bytes``.

        ``out`` is any writable C-contiguous buffer of ``ID_DTYPE`` items --
        ``np.empty(len(keys), dtype=index.ID_DTYPE)`` is the usual one -- so a hot loop can reuse
        one array. The first ``len(keys)`` items are written; the rest are left as they were. A
        read-only, strided or mistyped buffer raises ``BufferError``; one shorter than ``keys``
        raises ``ValueError``. With no keys nothing is written and ``out`` need only be a
        writable buffer.
        """

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null comes
        back as ``MISSING_ID``."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint32 here); the width differs between
    the index types, so read it from the class rather than hardcoding one."""

    MISSING_ID: ClassVar[int]
    """The ``ids_of_bytes`` item standing for an absent key."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> CompactHashIndex:
        """Reconstruct from a ``to_bytes`` blob.

        Every length the index will read is checked against the bytes present, so arbitrary input
        raises ``ValueError`` rather than misbehaving. A blob written before 1.0 is refused: its
        perfect hash came from a crate this version no longer links, so rebuild from the keys.
        """
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> CompactHashIndex:
        """Load a file written by ``save``. Validated like ``from_bytes``."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> CompactHashIndex:
        """Memory-map a file written by ``save`` and borrow it zero-copy.

        One obligation, and it is about the mapping rather than the bytes: the file must not be
        modified or truncated by any process while the index is alive (see
        ``StringIndex.load_mmap``). The header is validated as in ``from_bytes``; the payload
        checksum is skipped by design, and ``load_mmap_verified`` adds it back.
        """
    @staticmethod
    def load_mmap_verified(path: str | os.PathLike[str]) -> CompactHashIndex:
        """``load_mmap`` plus the payload checksum ``load`` makes: one pass over the mapping at
        load, the bulk still borrowed. Same obligation as ``load_mmap``.
        """

@final
class ClosedHashIndex:
    """Minimal perfect hash and nothing else: ``string -> dense id`` for a closed vocabulary.

    ``id`` never says absent: a member's id, or some id in ``[0, n)`` for any other string. The
    index is the perfect hash alone, about 0.24 bytes per key. Use it when every query is a
    member by construction; ``CompactHashIndex`` the moment a stranger can ask. A key is a
    ``str`` or ``bytes`` wherever one is taken, as in ``CompactHashIndex``.
    """

    def __new__(cls, items: Iterable[str | bytes]) -> ClosedHashIndex: ...
    @staticmethod
    def build_to_file(items: Iterable[str | bytes], path: str | os.PathLike[str]) -> int:
        """The constructor for a corpus that does not fit in memory, written straight to ``path``.

        The keys, in any order, are hashed as they come and their 16-byte pairs sorted in runs
        that spill beside the output; the perfect hash is built from the merged runs a chunk at a
        time, so neither the corpus nor its hashes are ever held whole. Byte for byte what the
        constructor and ``save`` write. Returns the number of distinct keys written; an iterable
        that raises aborts the build with ``path`` untouched.
        """
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def is_empty(self) -> bool: ...
    def id(self, key: str | bytes) -> int:
        """Dense id of ``key`` if it is a member; some id in ``[0, n)`` otherwise, ``0`` for an
        empty index. Nothing stored can tell the two apart, so there is no ``__contains__`` and
        no ``__getitem__``."""

    def ids_of(self, keys: Sequence[str | bytes]) -> list[int]: ...
    def ids_of_bytes(self, keys: Sequence[str | bytes]) -> bytes:
        """Batched ``id`` packed into a buffer: one 4-byte native-endian item per key, aligned
        with ``keys``, for ``np.frombuffer(buf, dtype=index.ID_DTYPE)``.

        The ``bytes`` in the name is the output format, not the keys': keys are ``str`` or
        ``bytes``, as every lookup of this index and of ``CompactHashIndex`` takes them."""

    def ids_into(self, keys: Sequence[str | bytes], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns: any writable C-contiguous
        buffer of ``ID_DTYPE`` items at least ``len(keys)`` long. A read-only, strided or
        mistyped buffer raises ``BufferError``; one shorter than ``keys`` raises ``ValueError``."""

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null raises
        ``ValueError``: a closed vocabulary has no id for it."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint32)."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> ClosedHashIndex:
        """Reconstruct from a ``to_bytes`` blob; arbitrary input raises ``ValueError``."""
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> ClosedHashIndex:
        """Load a file written by ``save``. Validated like ``from_bytes``. There is no
        ``load_mmap``: the whole blob is the perfect hash, read into memory either way."""

@final
class DictIndex:
    """Ordered dictionary with the key stored for every id: exact ``string <-> rank`` both ways.

    Ids are ranks: ``id(key)`` is the number of keys below it, ``key(id)`` the key at that rank,
    ``lower_bound(key)`` the rank a key would have, so every range of keys is a range of ids. The
    sorted keys are front-coded in blocks with the suffixes under a static symbol table:
    2.62 bytes per key on real words, 56 % below ``StringIndex``. Prefix and range are order
    lookups, so it answers those itself; a fuzzy query needs an automaton and stays with
    ``StringIndex``. ``block=512`` stores 2.51 bytes per key, well under ``marisa-trie``, for a
    slower reverse lookup.
    """

    def __new__(
        cls,
        items: Iterable[str],
        block: int | Literal["fast", "balanced", "compact"] = 256,
        micro: int | None = None,
        labels: bool = False,
    ) -> DictIndex:
        """``block`` keys per block, ``1..=1024``. The block is what a stored head and its arrays
        are shared over; it is split into microblocks of 16 to 32 -- the smallest divisor of the
        block at or above its square root -- and a lookup scans one restart a microblock plus one
        microblock, ``block / micro + micro - 2`` entries rather than ``block - 1``.
        32 / 64 / 128 / 256 / 512 / 1024 gave 2.84 / 2.71 / 2.65 / 2.62 / 2.51 / 2.50 bytes per key
        on the dictionary, every one under ``marisa-trie``'s 2.955 floor there. A name stands for
        a point on that curve: ``"fast"`` is 128 in microblocks of 8, ``"balanced"`` 256 and
        ``"compact"`` 1024.
        ``micro`` sets the microblock size instead, ``1..=block`` and dividing it: at the default
        block, 128 stored 0.11--0.34 bytes per key less than the default 16 on fourteen corpora
        (2.62 -> 2.44 on the dictionary), for a longer scan whose cost is not measured yet.
        ``labels=True`` tries a dictionary of the corpus's trie labels as well and keeps it where
        the blob comes out smaller -- at block 1024 a million paths go 9.093 -> 8.501 bytes per
        key, under ``marisa-trie``'s 8.81 at its smallest; titles, URLs and identifiers
        1.1--1.6 %, domains 0.6 % -- otherwise the bytes are the plain build's. A member lookup
        then reads 1.5 labels on average, +24 % instructions on those paths and +6--10 %
        elsewhere, counted and not yet timed, which is why it is off by default."""

    @staticmethod
    def from_sorted(items: Iterable[str], block: int = 256) -> DictIndex:
        """Build from keys already in ascending byte order; a key below its predecessor raises
        ``ValueError``. Adjacent duplicates are dropped, and the index is the constructor's, byte
        for byte. ``block`` is keys a block, ``1..=1024``; the named profiles, ``micro`` and
        ``labels`` are the constructor's alone."""

    @staticmethod
    def build_to_file(
        items: Iterable[str],
        path: str | os.PathLike[str],
        block: int | Literal["fast", "balanced", "compact"] = 256,
        micro: int | None = None,
        labels: bool = False,
    ) -> int:
        """The constructor for a corpus that does not fit in memory, written straight to `path`.

        The keys are taken in one pass, in any order: every 256 MiB of them is sorted in memory and
        spilled as a run to a temporary directory beside `path`, and the runs are merged back. The
        block data goes into the file as it is encoded, so what is still held is the block heads,
        the per-block arrays and one start a microblock -- roughly
        ``(mean head length + 20) / block + 8 / micro`` bytes per key. The
        file is exactly what the constructor followed by ``save`` would have written. Returns the
        number of distinct keys. If the iterable raises, the build is abandoned with `path`
        untouched. ``micro`` and ``labels`` are the constructor's; ``labels=True`` walks the keys
        five times rather than three and holds, while it chooses, a filter of 2-4 bytes a key and
        each label seen twice.
        """

    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    @property
    def block(self) -> int:
        """Keys per block, as given at build time."""

    def route_microblocks(self) -> int:
        """Derive the words that send a lookup straight to its microblock, once, and return the
        bytes they take.

        Every lookup -- ``id``, ``ids_of``, ``lower_bound`` and the order queries -- walks one
        block's restart run to the microblock it scans. Routed, it compares eight bytes of every
        restart at once and walks the run only where the query's eight bytes tie one. Against the
        same index unrouted, at the default block, ``id`` took 19-31 % less time on twelve corpora
        of thirteen at a million keys and 13-22 % on six at ten million; ``paths``, whose restarts
        tie, did not move.

        The words are ``8 / micro`` bytes a key -- 0.5 at the default block, 0.25 at 1024 -- held
        beside the index and in no blob, so a routed index takes that much more memory than
        ``serialized_len()`` says. Deriving them reads the start of every block, which a
        ``load_mmap`` index otherwise leaves on disk until a query needs it. A second call derives
        nothing.
        """

    def id(self, key: str) -> int | None: ...
    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Rank of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Rank of ``key``, or ``default`` (``None`` unless given)."""

    def lower_bound(self, key: str) -> int:
        """The rank of the first key not below ``key``: its own id if it is a member, otherwise
        the id it would have, ``len(self)`` past every key. Two of these bound a range of keys as
        a range of ids."""

    def prefix(self, prefix: str, limit: int | None = None) -> list[tuple[str, int]]:
        """``(key, id)`` pairs whose key starts with ``prefix``. A sorted dictionary answers this
        as a range, so nothing is scanned that is not returned; ``limit`` stops early."""

    def common_prefix(self, query: str) -> list[tuple[str, int]]:
        """Every key that is a prefix of ``query``, shortest first -- the reverse of ``prefix``.

        The dictionary-matching query: given a vocabulary and a position in a sentence, the entries
        that start there. One order lookup per character boundary of ``query``.
        """

    def longest_prefix(self, query: str) -> tuple[str, int] | None:
        """The longest key that is a prefix of ``query``, or ``None`` -- the longest match."""

    def range(self, lo: str, hi: str, limit: int | None = None) -> list[tuple[str, int]]: ...
    def range_count(self, lo: str, hi: str) -> int: ...
    def prefix_count(self, prefix: str) -> int: ...
    def prefix_id_range(self, prefix: str) -> tuple[int, int]: ...
    def successor(self, query: str) -> tuple[str, int] | None: ...
    def predecessor(self, query: str) -> tuple[str, int] | None: ...
    def key(self, id: int) -> str | None: ...
    def keys_of(self, ids: Sequence[int]) -> list[str | None]: ...
    def ids_of(self, keys: Sequence[str]) -> list[int | None]: ...
    def ids_of_bytes(self, keys: Sequence[str]) -> bytes:
        """Batched ``id`` packed into a buffer: one 8-byte native-endian item per key, aligned
        with ``keys``, ``MISSING_ID`` where a key is absent, for
        ``np.frombuffer(buf, dtype=index.ID_DTYPE)``.

        The ``bytes`` in the name is the output format, not the keys': keys here are ``str``.
        ``bytes`` keys are taken by every lookup of ``CompactHashIndex`` and ``ClosedHashIndex``,
        this method of theirs included."""

    def ids_into(self, keys: Sequence[str], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns: any writable C-contiguous
        buffer of ``ID_DTYPE`` items at least ``len(keys)`` long. A read-only, strided or
        mistyped buffer raises ``BufferError``; one shorter than ``keys`` raises ``ValueError``."""

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null comes
        back as ``MISSING_ID``."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint64)."""

    MISSING_ID: ClassVar[int]
    """The ``ids_of_bytes`` item standing for an absent key."""

    def __iter__(self) -> Iterator[tuple[str, int]]: ...
    def iter_after(self, after: str) -> Iterator[tuple[str, int]]:
        """``iter(index)`` resumed after ``after``, which is excluded whether or not it is a key:
        hand back the last key a scan processed and get the rest, lazily."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> DictIndex:
        """Reconstruct from a ``to_bytes`` blob; arbitrary input raises ``ValueError``."""
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> DictIndex:
        """Load a file written by ``save``, validated like ``from_bytes``."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> DictIndex:
        """Memory-map a file written by ``save`` and borrow the keys, the block data and the two
        offset arrays from it; the header, the symbol table and the per-block samples (eight bytes
        a block) are what the load reads.

        One obligation, and it is about the mapping rather than the bytes: the file must not be
        modified or truncated by any process while the index is alive (see
        ``StringIndex.load_mmap``). The framing is validated as in ``from_bytes``; the payload
        checksum and the walk over the per-block arrays are skipped by design, every access
        bounded instead, and ``load_mmap_verified`` adds them back.
        """
    @staticmethod
    def load_mmap_verified(path: str | os.PathLike[str]) -> DictIndex:
        """``load_mmap`` plus the checks ``load`` makes: one pass over the mapping at load, the
        keys and the block data still borrowed. Same obligation as ``load_mmap``.
        """

@final
class HashedDictIndex:
    """A ``DictIndex`` with a hash sidecar answering ``id(key)``: the dictionary's ranks at a
    hash index's lookup cost.

    Beside each key's slot in a minimal perfect hash the sidecar stores the key's rank and
    ``fingerprint_bits`` of a second hash, ``ceil(log2 n) + fingerprint_bits`` bits a key and
    about two for the perfect hash. ``id`` is one hash and a read of each table and never touches
    the dictionary; ``key``, ``prefix``, ``lower_bound``, ``range`` and iteration go to
    ``dict``, whose ids are the same.
    """

    @staticmethod
    def from_dict(dict: DictIndex, fingerprint_bits: int) -> HashedDictIndex:
        """Build the sidecar over ``dict``, storing ``fingerprint_bits`` (``0..=32``) of a second
        hash beside each key's rank. From one bit up, ``id`` answers a non-member with some rank
        at ``2 ** -fingerprint_bits``; at zero it is the dictionary's own exact search, and the
        sidecar serves ``id_unchecked``. The dictionary is shared with ``dict``, not copied."""

    @property
    def dict(self) -> DictIndex:
        """The dictionary the sidecar rides on, sharing its memory."""

    @property
    def fingerprint_bits(self) -> int: ...
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def id(self, key: str) -> int | None:
        """Rank of ``key``, or ``None``: a non-member is answered with a rank at
        ``2 ** -fingerprint_bits``, and never at zero bits."""

    def id_unchecked(self, key: str) -> int:
        """Rank of ``key`` without any membership check: a member's rank, and some rank below
        ``len()`` for anything else. The fastest lookup for a closed vocabulary."""

    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Rank of ``key``, raising ``KeyError`` if ``id`` says it is absent. There is no
        ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an immutable
        ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Rank of ``key``, or ``default`` (``None`` unless given)."""

    def ids_of(self, keys: Sequence[str]) -> list[int | None]: ...
    def ids_of_bytes(self, keys: Sequence[str]) -> bytes:
        """Batched ``id`` packed into a buffer: one 8-byte native-endian item per key, aligned
        with ``keys``, ``MISSING_ID`` where a key is absent, for
        ``np.frombuffer(buf, dtype=index.ID_DTYPE)``.

        The ``bytes`` in the name is the output format, not the keys': keys here are ``str``.
        ``bytes`` keys are taken by every lookup of ``CompactHashIndex`` and ``ClosedHashIndex``,
        this method of theirs included."""

    def ids_into(self, keys: Sequence[str], out: Buffer) -> None:
        """``ids_of_bytes`` written into memory the caller owns: any writable C-contiguous
        buffer of ``ID_DTYPE`` items at least ``len(keys)`` long. A read-only, strided or
        mistyped buffer raises ``BufferError``; one shorter than ``keys`` raises ``ValueError``."""

    def ids_of_arrow(self, column: object) -> bytes:
        """``ids_of_bytes`` over an Arrow ``utf8``/``large_utf8`` column — a pyarrow ``Array``
        or ``ChunkedArray``, a pandas ``ArrowDtype`` column, a polars ``Series`` — read straight
        from its offset and data buffers, so no Python string exists per key. A null comes
        back as ``MISSING_ID``."""

    def ids_into_arrow(self, column: object, out: Buffer) -> None:
        """``ids_of_arrow`` written into ``out``, as ``ids_into`` does for a list."""

    ID_DTYPE: ClassVar[str]
    """``numpy`` dtype of one ``ids_of_bytes`` item (uint64)."""

    MISSING_ID: ClassVar[int]
    """The ``ids_of_bytes`` item standing for an absent key."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> HashedDictIndex:
        """Reconstruct from a ``to_bytes`` blob. Every length and every checksum, the
        dictionary's included, is validated, so arbitrary input raises ``ValueError``."""
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> HashedDictIndex:
        """Load a file written by ``save``. Validated like ``from_bytes``."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> HashedDictIndex:
        """Memory-map a file written by ``save`` and borrow the rank table and the dictionary
        from it; the perfect hash and the dictionary's per-block samples are what the load reads.

        One obligation, and it is about the mapping rather than the bytes: the file must not be
        modified or truncated by any process while the index is alive (see
        ``StringIndex.load_mmap``). The framing is validated as in ``from_bytes``; the checksums
        are skipped by design, and ``load_mmap_verified`` adds them back.
        """
    @staticmethod
    def load_mmap_verified(path: str | os.PathLike[str]) -> HashedDictIndex:
        """``load_mmap`` plus the checks ``load`` makes: one pass over the mapping at load, the
        bulk still borrowed. Same obligation as ``load_mmap``.
        """

@final
class DoubleArrayIndex:
    """Character-wise double-array trie for dictionary matching: ``common_prefix``,
    ``longest_prefix`` and ``occurrences`` at one load a character.

    Ids are ranks in byte order, the ids ``StringIndex`` assigns to the same keys. There is no
    reverse lookup: a ``StringIndex`` or ``DictIndex`` over the same keys spells an id back.
    """

    def __new__(cls, items: Iterable[str]) -> DoubleArrayIndex:
        """Build from an iterable of strings; duplicates are removed. Refused with ``ValueError``
        past 8 388 608 keys, 65 535 distinct characters or a trie of 8 388 608 slots -- about
        four million Chinese words, fewer long Latin ones."""

    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def id(self, key: str) -> int | None: ...
    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Dense id of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Dense id of ``key``, or ``default`` (``None`` unless given)."""

    def ids_of(self, keys: Sequence[str]) -> list[int | None]: ...
    def common_prefix(self, query: str) -> list[tuple[str, int]]:
        """Every key that is a prefix of ``query``, shortest first.

        The dictionary-matching query: given a vocabulary and a position in a sentence, the entries
        that start there. One load a character of ``query``, ending where no key continues.
        """

    def occurrences(self, text: str) -> list[tuple[int, int, int]]:
        """Every key in ``text``, as ``(start, end, id)`` with ``text[start:end]`` the key.

        Starts ascend, and within a start the shortest key comes first. The whole-text form of
        ``common_prefix`` that a dictionary segmenter runs at every character: one call per text
        instead of one per character, which is where a loop over the characters spends its time.
        Offsets count characters. The empty key, if the index holds it, is not reported.
        """

    def matches(self, text: str, *, word_boundary: bool = False) -> list[tuple[int, int, int]]:
        """The keys found in ``text`` by a leftmost-longest scan, as ``(start, end, id)``.

        At each start the longest key wins, the scan goes on after its end, and a start where no
        key begins moves one character on. The matches do not overlap and come in text order;
        offsets count characters; the empty key is never one. With ``word_boundary=True`` a match
        must also begin and end beside a character that is not a word character (alphanumeric, or
        ``_``) or at an edge of the text, and the longest key that does both wins. No case is
        folded: ``casefold()`` the keys and the text alike to ignore case. The worst case is the
        text's length times the longest key's: a walk from each start, not an Aho-Corasick
        automaton.
        """

    def longest_prefix(self, query: str) -> tuple[str, int] | None:
        """The longest key that is a prefix of ``query``, or ``None`` -- the longest match."""

    def to_bytes(self) -> bytes: ...
    def serialized_len(self) -> int: ...
    @staticmethod
    def from_bytes(data: bytes) -> DoubleArrayIndex:
        """Reconstruct from a ``to_bytes`` blob; arbitrary input raises ``ValueError``. Every slot
        is walked at load, so a blob crafted to carry matching checksums answers wrong ids, never
        out-of-range ones."""
    def save(self, path: str | os.PathLike[str]) -> None: ...
    @staticmethod
    def load(path: str | os.PathLike[str]) -> DoubleArrayIndex:
        """Load a file written by ``save``, validated like ``from_bytes``."""
    @staticmethod
    def load_mmap(path: str | os.PathLike[str]) -> DoubleArrayIndex:
        """Memory-map the file and read the slots and the code table where they lie.

        The file must not be modified or truncated by any process while the index is alive: the
        bytes are borrowed, not copied, so a concurrent write is undefined behaviour rather than a
        stale answer (the Rust loader is ``unsafe fn``). Use ``load`` if the file may change.
        The payload checksum is skipped by design; the walk over every slot, which is what lets a
        query read without a bounds check, is not.
        """

@final
class Overlay:
    """Add and remove keys on top of an index that is expensive to rebuild.

    An index is built once from the whole key set, so adding one key has always meant rebuilding
    for the whole corpus. An overlay wraps one with the keys added since and the ids
    retired from it, leaving the base untouched and still usable.

    Ids are stable: an id is never reissued, removing a key does not renumber anything, and
    re-adding a removed key revives its original id. ``compact`` is the one operation that
    renumbers.
    """

    def __new__(cls, index: StringIndex | PerfectHashIndex | CompactHashIndex) -> Overlay: ...
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __contains__(self, key: str, /) -> bool: ...
    def is_empty(self) -> bool: ...
    def id_space(self) -> int:
        """How many ids have ever been issued; ``key`` is ``None`` at or above this."""

    def id(self, key: str) -> int | None: ...
    def contains(self, key: str) -> bool: ...
    def __getitem__(self, key: str, /) -> int:
        """Dense id of ``key``, raising ``KeyError`` if it is absent — the dict spelling of
        ``id``. There is no ``__setitem__`` and no ``keys`` / ``values`` / ``items``: this is an
        immutable ``str -> int`` lookup, not a mapping."""

    def get(self, key: str, default: _T | None = None) -> int | _T | None:
        """Dense id of ``key``, or ``default`` (``None`` unless given)."""

    def add(self, key: str) -> int:
        """Add ``key`` and return its id, reviving the id a removed key used to have."""

    def remove(self, key: str) -> bool:
        """Remove ``key``, returning whether it was there.

        Raises ``TypeError`` on a ``CompactHashIndex`` base, whose membership is probabilistic: a
        key it never held could retire a real key's id. Retire the id itself with ``retire_id``.
        """

    def retire_id(self, id: int) -> bool:
        """Retire ``id`` itself, returning whether it was live.

        The same tombstone ``remove`` sets, without the key lookup in front of it -- which over
        a ``CompactHashIndex`` base is what a false positive would corrupt, so there this is the
        only removal. An application that stored the id it was given when the key was added has the
        exact id to retire and needs no membership test. An id at or above ``id_space``, or one
        already retired, is ``False`` and changes nothing.
        """

    def key(self, id: int) -> str | None:
        """Key for ``id``. Raises ``TypeError`` on a ``CompactHashIndex`` base, which stores
        no keys."""

    def keys(self) -> list[str]:
        """Every live key. Raises ``TypeError`` on a ``CompactHashIndex`` base."""

    def compact(self) -> Overlay:
        """Fold the edits into a fresh base. This renumbers: ids do not survive it. Raises
        ``TypeError`` on a ``CompactHashIndex`` base."""

    def compact_to_file(self, path: str | os.PathLike[str]) -> int:
        """``compact`` written straight to ``path`` as the base's own blob, without the live
        keys ever being held in memory at once; load it with the base class's ``load`` or
        ``load_mmap`` and wrap it in a new ``Overlay``. Returns how many keys the file holds.
        Raises ``TypeError`` on a ``CompactHashIndex`` base."""

    def compact_with_remap(self) -> tuple[Overlay, bytes]:
        """``compact``, and the renumbering it did: one native-endian ``uint64`` per id the
        overlay had issued (``np.frombuffer(remap, dtype="uint64")``), the new id of each old one,
        ``2**64 - 1`` where the id was retired. Raises ``TypeError`` on a
        ``CompactHashIndex`` base."""

    def base(self) -> StringIndex | PerfectHashIndex | CompactHashIndex:
        """The index underneath, unchanged and shared with this overlay."""

    def to_bytes(self) -> bytes: ...
    def save(self, path: str | os.PathLike[str]) -> None:
        """Write ``to_bytes`` to ``path``, atomically: a crash or a full disk leaves the
        previous file intact rather than a truncated one under the real name."""

    @staticmethod
    def from_bytes(
        data: bytes, base: type[StringIndex] | type[PerfectHashIndex] | type[CompactHashIndex]
    ) -> Overlay:
        """Read a blob, rebuilding the base with ``base``'s own loader — pass the class itself.

        The blob records which base wrote it and a mismatch is refused, so the wrong class is an
        error rather than an unchecked read of bytes meant for something else.

        **Validated and checksummed throughout.** The header carries a check of its own and a hash
        of everything after it, verified before any of it is read, so a flipped bit anywhere raises
        ``ValueError`` rather than loading as a different key or a revived id. The framing is
        checked past the checksums too — the lengths, the additions and their UTF-8, the tombstones
        against the id space — and so is the base region, by that class's own loader.

        A blob written by ``0.12`` still loads, without the two checksums it does not carry; saving
        it again writes the current format and it gains them.
        """

    @staticmethod
    def from_untrusted_bytes(
        data: bytes, base: type[StringIndex] | type[PerfectHashIndex] | type[CompactHashIndex]
    ) -> Overlay:
        """``from_bytes`` for a blob **someone else wrote**.

        The overlay's own framing is checked identically either way. What changes is the loader the
        *embedded base* is handed to, and it matters for exactly one base: a ``StringIndex`` region
        can panic ``from_bytes`` (see ``StringIndex.from_untrusted_bytes``), and an overlay
        frame passes every check it makes for itself before that region is reached. Over the two
        hash bases this is the same work as ``from_bytes``, whose loaders are already total.
        """

    @staticmethod
    def load(
        path: str | os.PathLike[str],
        base: type[StringIndex] | type[PerfectHashIndex] | type[CompactHashIndex],
    ) -> Overlay:
        """``from_bytes`` from a file: checksummed and validated the same way."""
    @staticmethod
    def load_untrusted(
        path: str | os.PathLike[str],
        base: type[StringIndex] | type[PerfectHashIndex] | type[CompactHashIndex],
    ) -> Overlay:
        """``from_untrusted_bytes`` from a file."""

class BlobInfo(TypedDict):
    """What ``inspect`` reads out of a blob's header.

    Every field comes from the framing and none is checked against the contents: a blob that
    inspects cleanly may still fail to load, and the sizes are what the header claims. ``keys`` is
    the key count -- for an overlay, the live keys -- and is ``None`` only for an overlay over a
    base this library did not write. ``mph_bytes`` is the perfect hash's region where there is one
    (``8 * mph_bytes / keys`` is its bits per key); ``arena_bytes`` is the key arena of a
    ``PerfectHashIndex``, the fingerprint table of a ``CompactHashIndex``, the keys and block
    data of a ``DictIndex``, the rank table of a ``HashedDictIndex`` or the slot array of a
    ``DoubleArrayIndex``; ``side_entries`` the keys in a hash index's collision side table;
    ``fingerprint_bits`` the width a ``CompactHashIndex`` or a ``HashedDictIndex`` was built
    with.
    """

    kind: Literal[
        "StringIndex",
        "PerfectHashIndex",
        "CompactHashIndex",
        "ClosedHashIndex",
        "DictIndex",
        "Mphf",
        "Overlay",
        "HashedDictIndex",
        "DoubleArrayIndex",
    ]
    format: str
    bytes: int
    keys: int | None
    fingerprint_bits: int | None
    mph_bytes: int | None
    arena_bytes: int | None
    side_entries: int | None
    overlay: OverlayInfo | None

class OverlayInfo(TypedDict):
    """An overlay's own sections, and its base inspected in turn.

    ``base_tag`` is the base type's tag in the blob (1 ``StringIndex``, 2 ``PerfectHashIndex``,
    3 ``CompactHashIndex``); ``base`` is that region inspected, ``None`` for a tag this library
    does not know; ``additions`` the keys added on top of the base and ``retired`` the ids a
    removal retired.
    """

    base_tag: int
    base: BlobInfo | None
    additions: int
    retired: int

def inspect(blob: str | os.PathLike[str] | bytes) -> BlobInfo:
    """What a blob is, from its header alone: kind, format and sizes, without loading it.

    Over a path only the header and the footer are read, so an index of gigabytes inspects in
    microseconds; an overlay's tombstone words are read too, to count its retired ids. Nothing
    is decoded or verified. Bytes that are not a lexindex blob, or a header
    whose lengths run past the end, raise ``ValueError``; so does a blob from before 1.0, with the
    type to rebuild it in the message.
    """

class Estimate(TypedDict):
    """What one index would weigh on the keys ``plan`` was given.

    ``bytes`` is the size of its serialised blob and ``bytes_per_key`` that over the number of
    distinct keys. ``block`` is the block a ``DictIndex`` or a ``HashedDictIndex`` was priced at
    and ``None`` for every other index, and ``micro`` the keys a microblock holds at that block.
    ``resident_bytes`` is what a mapped load holds once every page has been read: the blob, and the
    heap of the tables a load derives. ``build_secs`` is a modelled build time on this crate's own
    machine, an ordering like ``nanos`` and never a prediction of yours. ``measured`` is ``True``
    when the index was built rather than modelled,
    which is what happens below the 100 000-key sample size.

    ``nanos`` is the modelled cost of one ``id(key)`` -- or, ranked by a ``Workload``, of
    the workload's mean operation -- and is never measured: it comes from a fit to 240 cells timed
    on this crate's own machine, with a mean absolute error of 6-12 % on ``id(key)``. It is
    accurate enough to order the candidates and nowhere near accurate enough to quote as your own
    latency.
    """

    kind: Literal[
        "CompactHashIndex",
        "ClosedHashIndex",
        "PerfectHashIndex",
        "StringIndex",
        "DictIndex",
        "HashedDictIndex",
        "DoubleArrayIndex",
    ]
    bytes: int
    bytes_per_key: float
    block: int | None
    micro: int | None
    resident_bytes: int
    build_secs: float
    measured: bool
    nanos: float

class Plan(TypedDict):
    """What ``plan`` priced: the ranking, the shape of the corpus and the caveats.

    ``estimates`` is every index that answers what was asked, in the objective's order, and
    ``best`` is its first entry. ``keys`` counts the distinct keys, ``mean_length`` is their mean
    length in bytes and ``mean_lcp`` the mean prefix an adjacent pair shares -- the difference
    between the two is the suffix a front-coded format actually stores. ``pareto`` is the candidates
    no other beats on both ``bytes`` and ``nanos``, smallest first: the whole trade the corpus
    offers, with ``best`` always on it.

    ``close`` says the two cheapest are within 1.3x of each other, which is inside what an estimate
    can separate; ``thin`` says the mean suffix is under two bytes, where a compression ratio read
    from a sample stops carrying to full density. Either one means build both and measure rather
    than trust the ranking. ``text`` is all of it as the paragraph the Rust ``Plan`` prints.
    """

    keys: int
    mean_length: float
    mean_lcp: float
    best: Estimate
    estimates: list[Estimate]
    pareto: list[Estimate]
    close: bool
    thin: bool
    text: str

class Workload(TypedDict, total=False):
    """How often each operation is asked of the index, for ``plan`` to rank by.

    The weights are relative -- ``{"hits": 9, "misses": 1}`` is nine hits to a miss, and so is
    ``{"hits": 900, "misses": 100}`` -- so counts read off a log serve as they are. ``hits`` and
    ``misses`` are ``id(key)`` on a member and on a stranger, ``reverse`` is ``key(id)``,
    ``prefix`` is a prefix or range query, priced as a ``prefix_count``, and ``common_prefix`` and
    ``longest_prefix`` are those queries. ``batch`` is the keys an ``ids_of`` call holds, for the
    hits and the misses.

    Every operation is a question the index has to answer, so it adds to the keyword arguments: a
    share of ``reverse`` rules out the two indexes that store no keys, ``prefix`` asks for an
    ordered one, and ``common_prefix`` and ``longest_prefix`` for one that can walk a query. A
    workload that asks nothing is ``"latency"``.
    """

    hits: int
    misses: int
    reverse: int
    prefix: int
    common_prefix: int
    longest_prefix: int
    batch: int

def plan(
    keys: Iterable[str],
    *,
    reverse: bool = False,
    ordered: bool = False,
    prefix: bool = False,
    common_prefix: bool = False,
    fuzzy: bool = False,
    closed_vocabulary: bool = False,
    objective: Literal["memory", "latency", "balanced"] | Workload = ...,
) -> Plan:
    """What each index would cost on these keys, and which of them answer your questions.

    Seven indexes with seven corpus-specific size curves is a choice nobody should have to make from
    a README table: the spread between them on one corpus is larger than the spread of any one of
    them across corpora. The keys are sorted once and priced from the statistics the formats are
    actually paid in -- the count, the mean length, the shared prefixes.

    The three numbers no statistic gives -- what the symbol table squeezes a suffix into, the bytes
    an fst spends a key, the bits the perfect hash spends per key -- come from builds of two
    100 000-key draws, one uniform over the corpus and one of runs of consecutive keys, so past that
    size every entry is a model and ``measured`` is ``False``. Scored against the built blob on 23
    corpora of half a million to ten million keys, at each of the three priced ``DictIndex``
    blocks, that estimate lands within 1.6 % median, 5.3 % at the 90th percentile and 8.3 % at
    worst; ``StringIndex`` within 1.1 / 6.7 / 11.7 over 19 corpora, because an fst merges equal
    right-languages and how much it merges is a property of the *density* of the whole key set
    rather than of any statistic of it. A dense id space is where that still breaks: ten million
    decimal ids merge to 356 bytes whole, no draw of a hundred thousand of them can see it, and the
    estimate reads about a hundredfold high. The ranking survives -- a hundred times almost nothing
    is still far under every other index, so a plan picks the fst -- but ``thin`` is set and the
    byte count is not one to quote. Below the
    sample size nothing is modelled: the candidates are built and reported at what they weigh.

    The ``DictIndex`` block is a candidate rather than a default: 32, 256 and 1024 are three rows
    of the ranking, each with its own ``bytes``, ``nanos`` and ``block``, so an objective picks a
    block as well as a kind.

    The keyword arguments say what the index has to be able to do -- ``key(id)`` as well as
    ``id(key)``; ids in lexicographic order; prefix and range queries; the keys that are prefixes
    of a query; fuzzy search. An index that cannot answer one of them is left out of the ranking
    rather than ranked last. The vocabulary is **open** by default: a key the index never held has
    to be answered as one, as with Rust's ``Needs::default()`` and on the command line.
    ``closed_vocabulary=True`` is the promise that every key you will ask about is in ``keys``, and
    puts the two probabilistic indexes back, which is where their size comes from.

    ``objective`` is what the ranking is *for*: ``memory`` (the default, the smallest blob),
    ``latency`` (the fastest ``id(key)``, from the model behind ``nanos``), ``balanced``
    (whichever candidate gives up least on either), or a ``Workload`` -- a mapping from
    operation to weight such as ``{"hits": 9, "misses": 1, "batch": 64}`` -- ranked by its mean
    operation. The candidates and their sizes do not change with it; only the order, and so
    ``best``, do -- except that a workload's operations add to what the index has to answer.
    """
