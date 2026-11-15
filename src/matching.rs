//! Leftmost-longest matching of a lexicon against running text, shared by the two indexes that
//! walk a text's prefixes: [`StringIndex`](crate::StringIndex) and
//! [`DoubleArrayIndex`](crate::DoubleArrayIndex).

/// Where a match of `for_each_match` may begin and end.
///
/// `#[non_exhaustive]`, so that a boundary of another kind can be added without a breaking change.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MatchBoundary {
    /// Anywhere: a key matches wherever it occurs, inside a word as well.
    #[default]
    Any,
    /// Between words only: the character before a match and the character after it are not word
    /// characters, or are past an edge of the text. A word character is one that is alphanumeric
    /// in Unicode (the properties Alphabetic and Numeric), or `_`; flashtext's default is the 63
    /// ASCII characters `[A-Za-z0-9_]`, so outside ASCII the two differ. Han and kana are
    /// alphanumeric, so a run of Chinese or Japanese is one word: `Word` finds a key in it only
    /// when the key spans the whole run, and [`Any`](Self::Any) is the boundary for a script
    /// written without spaces. A combining mark is not a word character, so in decomposed (NFD)
    /// text a match can end before one, inside a grapheme: give the keys and the text one Unicode
    /// normalisation form, NFC for choice. No case is folded.
    Word,
}

impl MatchBoundary {
    /// Whether a match may begin at byte `at` of `text`, a character boundary.
    #[inline(always)]
    pub(crate) fn opens(self, text: &str, at: usize) -> bool {
        match self {
            Self::Any => true,
            Self::Word => !text[..at].chars().next_back().is_some_and(is_word),
        }
    }

    /// Whether a match may end at byte `at` of `text`, a character boundary.
    #[inline(always)]
    pub(crate) fn closes(self, text: &str, at: usize) -> bool {
        match self {
            Self::Any => true,
            Self::Word => !text[at..].chars().next().is_some_and(is_word),
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// An index that reports every key that is a prefix of a query, shortest first, as
/// `f(end, id)` with the key `&query[..end]`.
pub(crate) trait PrefixWalk {
    fn prefixes(&self, query: &str, f: impl FnMut(usize, u64));
}

/// The matches of `idx`'s keys in `text`, one prefix walk a start: at each start the longest key
/// that `boundary` admits wins, the scan goes on after it, and a start with none moves one
/// character on. `f(start, end, id)` in bytes; the empty key is never a match.
#[inline(always)]
pub(crate) fn leftmost_longest(
    idx: &impl PrefixWalk,
    text: &str,
    boundary: MatchBoundary,
    mut f: impl FnMut(usize, usize, u64),
) {
    let mut start = 0;
    while let Some(first) = text[start..].chars().next() {
        let mut longest = None;
        if boundary.opens(text, start) {
            idx.prefixes(&text[start..], |len, id| {
                if len > 0 && boundary.closes(text, start + len) {
                    longest = Some((len, id));
                }
            });
        }
        match longest {
            Some((len, id)) => {
                f(start, start + len, id);
                start += len;
            }
            None => start += first.len_utf8(),
        }
    }
}
