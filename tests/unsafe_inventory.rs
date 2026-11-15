//! `SECURITY.md` counts the crate's `unsafe` in words, area by area, and those words are a claim a
//! reader relies on. This recounts the source and holds each number in the text to the count, so
//! an `unsafe` added or removed without the paragraph that justifies it fails here.
//!
//! The count is lexical: comments and literals are blanked, and so are the modules compiled only
//! for tests (`#[cfg(test)]`, `#[cfg(all(test, ..))]`) and `src/dict_index/tests.rs`. A block is
//! `unsafe {`; an `unsafe extern "C" fn` is not counted as an `unsafe fn`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Area {
    Core,
    Capi,
    Python,
}

#[derive(Default, Debug, PartialEq)]
struct Counts {
    blocks: usize,
    fns: usize,
    extern_fns: usize,
    impls: usize,
    traits: usize,
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `src` with every comment, string and character literal replaced by spaces, newlines kept, and
/// each string left as its two quotes, so that `extern "C"` still reads as an extern.
fn blank(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let keep_lines = |out: &mut Vec<u8>, part: &[u8]| {
        out.extend(part.iter().map(|&c| if c == b'\n' { b'\n' } else { b' ' }));
    };
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            let end = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            keep_lines(&mut out, &rest[..end]);
            i += end;
        } else if rest.starts_with(b"/*") {
            let (mut depth, mut j) = (1, 2);
            while depth > 0 && j < rest.len() {
                if rest[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if rest[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            keep_lines(&mut out, &rest[..j]);
            i += j;
        } else if let Some(hashes) = raw_string_start(b, i) {
            let open = i + 1 + usize::from(b[i] == b'b') + hashes + 1;
            let close: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', hashes))
                .collect();
            let end = b[open..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(b.len(), |p| open + p + close.len());
            out.extend_from_slice(b"\"\"");
            keep_lines(&mut out, &b[i..end][2..]);
            i = end;
        } else if b[i] == b'"' || (rest.starts_with(b"b\"") && !ident_before(b, i)) {
            let mut j = i + if b[i] == b'b' { 2 } else { 1 };
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            out.extend_from_slice(b"\"\"");
            keep_lines(&mut out, &b[i..=j.min(b.len() - 1)][2..]);
            i = j + 1;
        } else if b[i] == b'\'' {
            // A character literal closes within a few bytes; a lifetime or a label does not.
            let len = if rest.get(1) == Some(&b'\\') {
                // The escaped character first: `'\''` closes at the third quote.
                rest[3..].iter().position(|&c| c == b'\'').map(|p| p + 4)
            } else {
                let w = std::str::from_utf8(&rest[1..rest.len().min(5)])
                    .or_else(|e| std::str::from_utf8(&rest[1..1 + e.valid_up_to()]))
                    .unwrap()
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
                (rest.get(1 + w) == Some(&b'\'')).then_some(w + 2)
            };
            match len {
                Some(len) => {
                    keep_lines(&mut out, &rest[..len]);
                    i += len;
                }
                None => {
                    out.push(b'\'');
                    i += 1;
                }
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn ident_before(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
}

/// The number of `#`s of a raw string literal starting at `i`, if one does.
fn raw_string_start(b: &[u8], i: usize) -> Option<usize> {
    if ident_before(b, i) {
        return None;
    }
    let at = i + match b[i..] {
        [b'r', ..] => 1,
        [b'b', b'r', ..] => 2,
        _ => return None,
    };
    let hashes = b[at..].iter().take_while(|&&c| c == b'#').count();
    (b.get(at + hashes) == Some(&b'"')).then_some(hashes)
}

/// `code` with every module whose attributes compile it only for tests blanked.
fn without_test_modules(code: &str) -> String {
    let mut out = code.to_string();
    let lines: Vec<&str> = code.split('\n').collect();
    let starts: Vec<usize> = std::iter::once(0)
        .chain(lines.iter().scan(0, |at, l| {
            *at += l.len() + 1;
            Some(*at)
        }))
        .collect();
    for (k, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let is_mod =
            t.starts_with("mod ") || t.starts_with("pub mod ") || t.starts_with("pub(crate) mod ");
        if !is_mod || !t.trim_end().ends_with('{') {
            continue;
        }
        let test_only = lines[..k]
            .iter()
            .rev()
            .take_while(|l| l.trim_start().starts_with("#["))
            .any(|l| l.contains("cfg(test") || l.contains("cfg(all(test"));
        if !test_only {
            continue;
        }
        let open = starts[k] + line.rfind('{').unwrap();
        let mut depth = 0;
        let mut end = open;
        for (j, c) in code[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + j + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        let blanked: String = code.as_bytes()[open..end]
            .iter()
            .map(|&c| if c == b'\n' { '\n' } else { ' ' })
            .collect();
        out.replace_range(open..end, &blanked);
    }
    out
}

/// What follows each `unsafe` keyword of `code`, counted.
fn count(code: &str, into: &mut Counts) {
    let words: Vec<&str> = code
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '{' || c == '"'))
        .flat_map(|w| {
            // `unsafe{`, `"C"` blanked to `""`, and `{` alone are words of their own.
            let mut parts = Vec::new();
            let mut rest = w;
            while let Some(p) = rest.find('{') {
                if p > 0 {
                    parts.push(&rest[..p]);
                }
                parts.push("{");
                rest = &rest[p + 1..];
            }
            if !rest.is_empty() {
                parts.push(rest);
            }
            parts
        })
        .filter(|w| !w.is_empty())
        .collect();
    for (k, w) in words.iter().enumerate() {
        if *w != "unsafe" {
            continue;
        }
        match &words[k + 1..words.len().min(k + 4)] {
            ["{", ..] => into.blocks += 1,
            ["fn", ..] => into.fns += 1,
            ["extern", "\"\"", "fn", ..] => into.extern_fns += 1,
            ["impl", ..] => into.impls += 1,
            ["trait", ..] => into.traits += 1,
            _ => {}
        }
    }
}

fn inventory() -> BTreeMap<Area, Counts> {
    let mut files = Vec::new();
    sources(&Path::new(ROOT).join("src"), &mut files);
    let mut areas: BTreeMap<Area, Counts> = BTreeMap::new();
    for path in files {
        let rel = path
            .strip_prefix(ROOT)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "src/dict_index/tests.rs" {
            continue;
        }
        let area = match rel.as_str() {
            "src/capi.rs" => Area::Capi,
            "src/python.rs" => Area::Python,
            _ => Area::Core,
        };
        let code = without_test_modules(&blank(&std::fs::read_to_string(&path).unwrap()));
        count(&code, areas.entry(area).or_default());
    }
    areas
}

fn number(word: &str) -> usize {
    const UNITS: [&str; 20] = [
        "zero",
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
    ];
    const TENS: [&str; 10] = [
        "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let w = word.to_lowercase();
    if w == "a" || w == "an" {
        return 1;
    }
    if let Some(n) = UNITS.iter().position(|&u| u == w) {
        return n;
    }
    let (tens, unit) = w.split_once('-').unwrap_or((&w, "zero"));
    let t = TENS
        .iter()
        .position(|&t| !t.is_empty() && t == tens)
        .unwrap_or_else(|| panic!("{word:?} is not a number in words"));
    10 * t + UNITS.iter().position(|&u| u == unit).unwrap()
}

/// The number spelled between `before` and `after` in the text, which must occur exactly once.
fn stated(text: &str, before: &str, after: &str) -> usize {
    let found: Vec<usize> = text.match_indices(before).map(|(i, _)| i).collect();
    assert_eq!(
        found.len(),
        1,
        "SECURITY.md: {before:?} occurs {} times",
        found.len()
    );
    let rest = &text[found[0] + before.len()..];
    let end = rest
        .find(after)
        .unwrap_or_else(|| panic!("SECURITY.md: no {after:?} after {before:?}"));
    number(rest[..end].trim())
}

#[test]
fn security_md_counts_every_unsafe_in_the_source() {
    let text = std::fs::read_to_string(Path::new(ROOT).join("SECURITY.md")).unwrap();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let want = BTreeMap::from([
        (
            Area::Core,
            Counts {
                blocks: stated(&text, "There are ", " `unsafe` blocks:"),
                fns: stated(&text, "The library contains ", " `unsafe fn`s."),
                extern_fns: 0,
                // `Send` and `Sync` for two types, then `Zeroed` for the unsigned integers.
                impls: stated(&text, "do that too. ", " `unsafe impl`s make")
                    + stated(
                        &text,
                        "`unsafe trait`, implemented for the ",
                        " unsigned integers",
                    ),
                traits: stated(&text, "`pages::Zeroed` is ", " `unsafe trait`"),
            },
        ),
        (
            Area::Capi,
            Counts {
                blocks: stated(
                    &text,
                    "read those pointers, and ",
                    " `unsafe` blocks under them",
                ),
                fns: stated(
                    &text,
                    "functions that take a pointer, ",
                    " internal `unsafe fn`s",
                ),
                extern_fns: stated(&text, "`capi` feature adds the ", " `unsafe extern \"C\"`"),
                impls: 0,
                traits: 0,
            },
        ),
        (
            Area::Python,
            Counts {
                blocks: stated(&text, "The `python` feature adds ", " more blocks:"),
                ..Counts::default()
            },
        ),
    ]);
    assert_eq!(inventory(), want, "the source, then SECURITY.md");
}
