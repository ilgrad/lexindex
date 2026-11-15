//! `lexindex`, the command line: price the indexes on a corpus, build one, say what a blob is, and
//! read the keys back out of it.
//!
//! A shell over `lexindex::plan`, the builders, `lexindex::inspect_file` and the indexes' own key
//! iterators, which computes nothing of its own — the ladder `plan` prints is `Plan`'s own
//! `Display`, and `--index auto` builds the index that ladder puts first. Everything is `run`, so
//! the argument parsing, the four subcommands and every error path are reachable from a unit test,
//! and two crates compile this file: the `lexindex` binary, whose `main` is three lines over `run`,
//! and the Python extension, whose `lexindex` command and `python -m lexindex` call the same `run`
//! — one program, whichever way it was installed.

use lexindex::{
    BlobInfo, BlobKind, DictIndex, DictLayout, DictProfile, DoubleArrayIndex, Estimate, IndexError,
    Kind, Needs, Objective, Overlay, OverlayBase, Plan, StringIndex, Workload, plan_file, plan_for,
};
use std::io::{BufRead, Write};
use std::path::Path;

#[cfg(feature = "mph")]
use lexindex::{ClosedHashIndex, CompactHashIndex, HashedDictIndex, PerfectHashIndex};

const USAGE: &str = concat!(
    "lexindex ",
    env!("CARGO_PKG_VERSION"),
    r#" — price, build and inspect string↔id indexes

usage:
  lexindex plan    <keys-file> [--objective NAME] [needs]
  lexindex build   <keys-file> <out-blob> [--index NAME] [--block SPEC] [--labels]
                   [--stream MODE] [--objective NAME] [needs]
  lexindex inspect <blob> [--sections] [--json]
  lexindex dump    <blob>

  plan     what every index that answers the needs would weigh, cheapest first
  build    build one index and save it; `--index auto` asks plan and builds the winner
  inspect  what a blob already on disk is, from its header alone; `--sections` reads a
           DictIndex whole and prints where its bytes went; `--json` prints the same
           fields as one JSON object on one line
  dump     the keys a blob holds, one per line, in id order — `dump | build` is the
           migration path off a format a later version stops reading

needs — what the index must be able to do. They narrow what `plan` ranks and what
`--index auto` may pick; with none of them the only question asked is an exact `id(key)`:
  --reverse    key(id) as well as id(key)
  --ordered    ids in lexicographic order, and in-order iteration
  --prefix     prefix and range queries (an ordered index)
  --common-prefix  every key that is a prefix of a query, and the longest
  --fuzzy      Levenshtein and subsequence queries

`plan` and `--index auto` assume an **open** vocabulary, as `Needs::default()` does: left to
itself the ranking is won by the index that answers a stranger with some member's id, and nothing
in the blob would later say so. Pass `--closed-vocabulary` when every key you will ask about is in
the file, and the two probabilistic indexes are ranked with the rest — `ClosedHashIndex` at
0.24 bytes a key, `CompactHashIndex` at 1.24. Naming an index with `--index` builds it whatever
the needs say.

options (`--name value` or `--name=value`):
  --objective N  what the ladder ranks by: memory (default, the smallest blob), latency
                 (the fastest id(key), modelled), balanced (nearest to both), or a
                 workload of op=weight pairs between commas, as in hits=9,misses=1 —
                 ops hits, misses, reverse, prefix, common_prefix, longest_prefix, and
                 batch=N for the keys an ids_of call holds. An op adds the need it asks
                 for. The nanoseconds are a model of this crate's own machine, never a
                 measurement of yours
  --index NAME   auto (default), dict, string, compact, closed, perfect, hashed,
                 double-array. hashed is HashedDictIndex with no fingerprint, so exact;
                 it and double-array hold the corpus to build. perfect under --ordered
                 numbers the keys in sorted order and holds the corpus to build too
  --block SPEC   keys per DictIndex block, with `--index dict`: 1..=1024, or one of
                 fast / balanced / compact (128 in microblocks of 8 / 256 / 1024)
  --labels       with `--index dict`: also try a dictionary of the corpus's trie labels
                 and keep it where the blob comes out smaller -- paths, URLs, titles --
                 for a lookup that reads more
  --stream MODE  when to build straight to the blob instead of holding the corpus:
                 auto (default), always, never, or the keys-file size past which to do
                 it (1000, 512M, 4G). `auto` is a quarter of the memory the machine
                 says is available. Needs a named `--index`: `auto` prices the corpus,
                 which means reading it
  --sections     with `inspect`, on a DictIndex: the blob's byte split
  --json         with `inspect`: one line of JSON instead of the text
  -h, --help     this text
  -V, --version  the version

A keys file is one key per line, UTF-8, in any order; `-` reads standard input. Duplicates
are removed by the builders. An empty line is skipped and the count is reported on stderr,
since a file that ends in a newline is the common case and an empty key is not. Invalid UTF-8
is an error naming the line rather than a replacement character, since an index built from
lossy bytes would hold keys the file does not.
"#
);

/// What went wrong, and whose fault it was.
#[derive(Debug)]
enum Fail {
    /// The command line did not parse. The usage text follows it and the exit code is 2.
    Usage(String),
    /// The work itself failed: a file that is not there, a blob that is not one, a build that
    /// could not finish. Exit code 1.
    Failed(String),
}

impl From<IndexError> for Fail {
    fn from(e: IndexError) -> Self {
        Fail::Failed(e.to_string())
    }
}

fn io_fail(e: std::io::Error) -> Fail {
    Fail::Failed(e.to_string())
}

/// Which optional arguments a subcommand takes. One outside its command's set is a usage error
/// rather than a silent no-op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Accepts {
    /// `dump`: the blob, and nothing else.
    Nothing,
    /// `inspect`: the blob, whether to read it whole, and whether to print JSON.
    Sections,
    /// `plan`: the needs.
    Needs,
    /// `build`: the needs, plus what to build and how.
    NeedsAndIndex,
}

/// `--index`: one named index, or the planner's pick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    Auto,
    One(Kind),
}

/// One subcommand's arguments, parsed.
#[derive(Debug)]
struct Cmd {
    positional: Vec<String>,
    needs: Needs,
    index: Choice,
    block: Option<DictLayout>,
    labels: bool,
    sections: bool,
    json: bool,
    stream: Stream,
    objective: Objective,
    /// Whether the vocabulary is open because nothing said it was closed, which is every run but
    /// one with `--closed-vocabulary`: the ladder is worth a line about what that left out.
    open_by_default: bool,
}

fn objective(name: &str) -> Result<Objective, Fail> {
    Ok(match name {
        "memory" => Objective::Memory,
        "latency" => Objective::Latency,
        "balanced" => Objective::Balanced,
        spec if spec.contains('=') => Objective::Workload(workload(spec)?),
        other => {
            return Err(Fail::Usage(format!(
                "--objective: `{other}` is not one of memory / latency / balanced, or a workload \
                 such as hits=9,misses=1"
            )));
        }
    })
}

/// `--objective hits=9,common_prefix=1,batch=64`: a workload, one `op=weight` between commas.
fn workload(spec: &str) -> Result<Workload, Fail> {
    let mut asked = Workload::default();
    for pair in spec.split(',') {
        let bad = || {
            Fail::Usage(format!(
                "--objective: `{pair}` is not op=weight, with op one of hits / misses / reverse / \
                 prefix / common_prefix / longest_prefix / batch"
            ))
        };
        let (op, weight) = pair.split_once('=').ok_or_else(bad)?;
        let weight: u64 = weight.parse().map_err(|_| bad())?;
        asked = match op {
            "hits" => asked.hits(weight),
            "misses" => asked.misses(weight),
            "reverse" => asked.reverse(weight),
            "prefix" => asked.prefix(weight),
            "common_prefix" => asked.common_prefix(weight),
            "longest_prefix" => asked.longest_prefix(weight),
            "batch" => asked.batch(u32::try_from(weight).map_err(|_| bad())?),
            _ => return Err(bad()),
        };
    }
    Ok(asked)
}

fn choice(name: &str) -> Result<Choice, Fail> {
    Ok(match name {
        "auto" => Choice::Auto,
        "dict" => Choice::One(Kind::Dict),
        "string" => Choice::One(Kind::String),
        "compact" => Choice::One(Kind::Compact),
        "closed" => Choice::One(Kind::Closed),
        "perfect" => Choice::One(Kind::Perfect),
        "hashed" => Choice::One(Kind::Hashed),
        "double-array" => Choice::One(Kind::DoubleArray),
        other => return Err(Fail::Usage(format!("--index: no such index `{other}`"))),
    })
}

/// `--stream`: when `build` writes the blob as it reads rather than holding the keys.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stream {
    /// Past a quarter of what the machine says is available.
    Auto,
    Always,
    Never,
    /// Past this many bytes of keys file.
    Above(u64),
}

/// Keys-file bytes past which `--stream auto` streams where the machine will not say what it has.
/// A build holds the corpus, the index it is making and the builder's working set at once, so a
/// file this size is already the larger part of a small machine.
const STREAM_FALLBACK: u64 = 1 << 30;

fn stream_mode(spec: &str) -> Result<Stream, Fail> {
    Ok(match spec {
        "auto" => Stream::Auto,
        "always" => Stream::Always,
        "never" => Stream::Never,
        other => Stream::Above(byte_size(other)?),
    })
}

/// A byte count, with an optional `K` / `M` / `G` for the binary multiples.
fn byte_size(spec: &str) -> Result<u64, Fail> {
    let (digits, scale) = match spec.chars().last() {
        Some('K' | 'k') => (&spec[..spec.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&spec[..spec.len() - 1], 1 << 20),
        Some('G' | 'g') => (&spec[..spec.len() - 1], 1 << 30),
        _ => (spec, 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or_else(|| {
            Fail::Usage(format!(
                "--stream: `{spec}` is neither a size (1000, 512M, 4G) nor one of auto / always / never"
            ))
        })
}

/// What the kernel says is available, in bytes. `MemAvailable` is the figure that accounts for
/// reclaimable cache, which is what a build actually gets to use; `None` wherever there is no
/// `/proc`, and `--stream auto` falls back to [`STREAM_FALLBACK`] there.
fn available_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

/// The size of the keys file when `build` should stream it, `None` when it should not. Standard
/// input never streams: the dictionary builder reads its source three times and the perfect hash
/// twice, and a pipe cannot be rewound.
fn stream_above(mode: Stream, path: &str) -> Option<u64> {
    let floor = match mode {
        Stream::Never => return None,
        Stream::Always => 0,
        Stream::Above(n) => n,
        // A build holds the corpus, the index it is making and the builder's own working set at
        // once, so a quarter of what is available is the point past which reading the file first
        // stops being the cheap option.
        Stream::Auto => available_memory().map_or(STREAM_FALLBACK, |free| free / 4),
    };
    if path == "-" {
        return None;
    }
    let bytes = std::fs::metadata(path).ok().filter(|m| m.is_file())?.len();
    (bytes >= floor).then_some(bytes)
}

/// A `--block` spec: one of the three named layouts, or a block of that many keys in the microblocks
/// it chooses. The bounds are `DictProfile`'s own, so the two cannot drift apart.
fn block_layout(spec: &str) -> Result<DictLayout, Fail> {
    let max = DictProfile::Compact.layout().block;
    let n = match spec {
        "fast" => return Ok(DictProfile::Fast.layout()),
        "balanced" => return Ok(DictProfile::Balanced.layout()),
        "compact" => return Ok(DictProfile::Compact.layout()),
        other => other.parse().map_err(|_| {
            Fail::Usage(format!(
                "--block: `{other}` is neither a number nor one of fast / balanced / compact"
            ))
        })?,
    };
    if (1..=max).contains(&n) {
        Ok(DictLayout::new(n))
    } else {
        Err(Fail::Usage(format!("--block: {n} is outside 1..={max}")))
    }
}

/// The value of `--name value` or `--name=value`, or a usage error naming the option.
fn value(
    args: &[String],
    at: &mut usize,
    name: &str,
    inline: Option<&str>,
) -> Result<String, Fail> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    let v = args
        .get(*at)
        .cloned()
        .ok_or_else(|| Fail::Usage(format!("{name} needs a value")))?;
    *at += 1;
    Ok(v)
}

/// Parse one subcommand's arguments: `want` positionals, and the options `accepts` allows.
/// `form` is how the command is spelled, for the message when the count is wrong.
fn parse(args: &[String], accepts: Accepts, want: usize, form: &str) -> Result<Cmd, Fail> {
    let mut cmd = Cmd {
        positional: Vec::new(),
        needs: Needs::default(),
        index: Choice::Auto,
        block: None,
        labels: false,
        sections: false,
        json: false,
        stream: Stream::Auto,
        objective: Objective::Memory,
        open_by_default: true,
    };
    let mut at = 0;
    while at < args.len() {
        let arg = &args[at];
        at += 1;
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (arg.as_str(), None),
        };
        match name {
            "--sections" if accepts == Accepts::Sections => cmd.sections = true,
            "--json" if accepts == Accepts::Sections => cmd.json = true,
            "--closed-vocabulary" if !matches!(accepts, Accepts::Nothing | Accepts::Sections) => {
                cmd.needs = cmd.needs.closed_vocabulary();
                cmd.open_by_default = false;
            }
            "--reverse" | "--ordered" | "--prefix" | "--common-prefix" | "--fuzzy"
                if !matches!(accepts, Accepts::Nothing | Accepts::Sections) =>
            {
                let flag = match name {
                    "--reverse" => &mut cmd.needs.reverse,
                    "--ordered" => &mut cmd.needs.ordered,
                    "--prefix" => &mut cmd.needs.prefix,
                    "--common-prefix" => &mut cmd.needs.common_prefix,
                    _ => &mut cmd.needs.fuzzy,
                };
                *flag = true;
            }
            "--objective" if !matches!(accepts, Accepts::Nothing | Accepts::Sections) => {
                cmd.objective = objective(&value(args, &mut at, name, inline)?)?;
            }
            "--index" if accepts == Accepts::NeedsAndIndex => {
                cmd.index = choice(&value(args, &mut at, name, inline)?)?;
            }
            "--block" if accepts == Accepts::NeedsAndIndex => {
                cmd.block = Some(block_layout(&value(args, &mut at, name, inline)?)?);
            }
            "--labels" if accepts == Accepts::NeedsAndIndex => cmd.labels = true,
            "--stream" if accepts == Accepts::NeedsAndIndex => {
                cmd.stream = stream_mode(&value(args, &mut at, name, inline)?)?;
            }
            "-" => cmd.positional.push(arg.clone()),
            other if other.starts_with('-') => {
                return Err(Fail::Usage(format!("no such option `{other}`")));
            }
            _ => cmd.positional.push(arg.clone()),
        }
    }
    if cmd.positional.len() != want {
        return Err(Fail::Usage(format!("expected `lexindex {form}`")));
    }
    Ok(cmd)
}

/// The keys of a file, one per line, and how many empty lines were dropped. `-` is standard input.
fn read_keys(path: &str, stdin: &mut dyn BufRead) -> Result<(Vec<String>, usize), Fail> {
    let mut opened;
    let src: &mut dyn BufRead = if path == "-" {
        stdin
    } else {
        opened = std::io::BufReader::new(
            std::fs::File::open(path).map_err(|e| Fail::Failed(format!("{path}: {e}")))?,
        );
        &mut opened
    };
    let (mut keys, mut blank) = (Vec::new(), 0);
    for (i, line) in src.lines().enumerate() {
        // `lines()` reports invalid UTF-8 as an `InvalidData` error, which is what this propagates:
        // the library takes `&str`, and a lossy conversion would index keys the file does not hold.
        let line = line.map_err(|e| Fail::Failed(format!("{path}:{}: {e}", i + 1)))?;
        if line.is_empty() {
            blank += 1;
        } else {
            keys.push(line);
        }
    }
    Ok((keys, blank))
}

fn note_blank(path: &str, blank: usize, err: &mut dyn Write) -> Result<(), Fail> {
    if blank > 0 {
        writeln!(err, "{path}: {blank} empty lines skipped").map_err(io_fail)?;
    }
    Ok(())
}

fn cmd_plan(
    cmd: &Cmd,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Fail> {
    let path = &cmd.positional[0];
    // A file is priced without being held: `plan_file` sorts it externally and counts the shape
    // during the merge, and the answer is the one `plan` gives for the same keys, to the byte.
    // Standard input cannot be sorted that way -- it cannot be read twice -- so it is read in.
    let ranked = if path == "-" {
        let (keys, blank) = read_keys(path, stdin)?;
        note_blank(path, blank, err)?;
        plan_for(&keys, cmd.needs, cmd.objective)?
    } else {
        plan_file(path, cmd.needs, cmd.objective)?
    };
    write!(out, "{ranked}").map_err(io_fail)?;
    note_open_vocabulary(cmd, &ranked, err)
}

/// What the ladder left out and how to ask for it back.
fn note_open_vocabulary(cmd: &Cmd, ranked: &Plan, err: &mut dyn Write) -> Result<(), Fail> {
    // The plan's needs rather than the command line's: a workload's operations add to them.
    let mut without = ranked.needs();
    without.exact = false;
    // And only when the default is what excluded them: an index that answers nothing but `id(key)`
    // is already ruled out by any other need, and a build without `mph` does not have one at all —
    // in either case the line would name something that was never a candidate.
    if !cmd.open_by_default || !cfg!(feature = "mph") || !Kind::Closed.answers(without) {
        return Ok(());
    }
    writeln!(
        err,
        "excluded: needs exact — CompactHashIndex (a bounded false-positive rate) and \
         ClosedHashIndex (a stranger gets some member's id). Pass --closed-vocabulary if every \
         key you will ask about is in this file, and they are ranked with the rest."
    )
    .map_err(io_fail)
}

fn cmd_build(cmd: &Cmd, stdin: &mut dyn BufRead, err: &mut dyn Write) -> Result<(), Fail> {
    // The plan prices every named `DictIndex` block and ranks them with the rest, so a block
    // alongside `auto` would ask the planner to choose one and then overrule its answer. Naming the
    // index is what naming its block goes with.
    if cmd.block.is_some() && cmd.index != Choice::One(Kind::Dict) {
        return Err(Fail::Usage(
            "--block is the DictIndex block size and needs `--index dict`".to_string(),
        ));
    }
    if cmd.labels && cmd.index != Choice::One(Kind::Dict) {
        return Err(Fail::Usage(
            "--labels is a DictIndex layout and needs `--index dict`".to_string(),
        ));
    }
    let (path, dest) = (&cmd.positional[0], Path::new(&cmd.positional[1]));
    let big = stream_above(cmd.stream, path);
    // What to build, decided before the keys are read wherever it can be. `--index auto` over a
    // file prices it with `plan_file`, which does not hold it either, so a ranked build streams as
    // readily as a named one; standard input is the exception, since it cannot be priced and then
    // read again. The block comes back with the kind -- the ladder names one on the winning line,
    // and building the default block instead would write a blob the quote does not describe.
    let decided = match cmd.index {
        Choice::One(kind) => Some((kind, cmd.block)),
        Choice::Auto if path != "-" => {
            let ranked = plan_file(path, cmd.needs, cmd.objective)?;
            write!(err, "{ranked}").map_err(io_fail)?;
            note_open_vocabulary(cmd, &ranked, err)?;
            let best = ranked.best();
            Some((best.kind, priced_layout(&best)))
        }
        Choice::Auto => None,
    };
    // Sorted ids rank the keys, which the perfect hash's file build takes in order rather than
    // sorting a file it never holds.
    let sorted_ids = cmd.needs.ordered;
    if let Some((kind, block)) = decided {
        if big.is_some() && can_stream(kind, sorted_ids) {
            let src = Source::new(path);
            let n = stream_to_file(kind, &src, dest, block, cmd.labels)?;
            note_blank(path, src.blank.get(), err)?;
            return note_written(kind.name(), n, dest, err);
        }
        if big.is_some() {
            note_no_stream(path, kind.name(), err)?;
        }
    }
    let (keys, blank) = read_keys(path, stdin)?;
    note_blank(path, blank, err)?;
    let (kind, block) = match decided {
        Some(pair) => pair,
        None => {
            let ranked = plan_for(&keys, cmd.needs, cmd.objective)?;
            write!(err, "{ranked}").map_err(io_fail)?;
            note_open_vocabulary(cmd, &ranked, err)?;
            let best = ranked.best();
            (best.kind, priced_layout(&best))
        }
    };
    let n = build_and_save(kind, &keys, dest, block, cmd.labels, sorted_ids)?;
    note_written(kind.name(), n, dest, err)
}

/// The layout a row of the ladder priced, so that what is built is the blob it quoted.
fn priced_layout(row: &Estimate) -> Option<DictLayout> {
    let (block, micro) = row.block.zip(row.micro)?;
    Some(DictLayout::new(block).with_micro(micro))
}

fn note_no_stream(path: &str, name: &str, err: &mut dyn Write) -> Result<(), Fail> {
    writeln!(
        err,
        "reading {path}: this file is large enough to build without holding it, but {name} has \
         no streaming build in this configuration."
    )
    .map_err(io_fail)
}

/// What was written, and what it cost a key.
fn note_written(name: &str, n: usize, dest: &Path, err: &mut dyn Write) -> Result<(), Fail> {
    let bytes = std::fs::metadata(dest)
        .map_err(|e| Fail::Failed(format!("{}: {e}", dest.display())))?
        .len();
    let per_key = bytes as f64 / n.max(1) as f64;
    writeln!(
        err,
        "wrote {}: {name} over {n} keys, {bytes} bytes ({per_key:.2} B/key)",
        dest.display()
    )
    .map_err(io_fail)
}

/// Whether `kind` has a streaming builder in this build. Where it does not, `build` falls back to
/// reading the corpus, which either works or fails with its own message about the missing feature.
fn can_stream(kind: Kind, sorted_ids: bool) -> bool {
    match kind {
        Kind::Dict | Kind::String => true,
        Kind::Compact | Kind::Closed => cfg!(feature = "mph"),
        // Its file build fills the arena through a mapping.
        Kind::Perfect => !sorted_ids && cfg!(all(feature = "mph", feature = "mmap")),
        _ => false,
    }
}

/// A keys file the streaming builders can read again — the dictionary reads its source three
/// times, the perfect hash twice — skipping empty lines. They take a plain `Iterator`, which
/// cannot carry a failure, so a read error ends the stream and is parked here for the caller to
/// find once the build has returned.
struct Source {
    path: std::path::PathBuf,
    failed: std::rc::Rc<std::cell::RefCell<Option<Fail>>>,
    blank: std::rc::Rc<std::cell::Cell<usize>>,
}

impl Source {
    fn new(path: &str) -> Self {
        Self {
            path: std::path::PathBuf::from(path),
            failed: std::rc::Rc::default(),
            blank: std::rc::Rc::default(),
        }
    }

    /// The keys, one per line. Each call reopens the file, and counts the empty lines of that
    /// pass alone.
    fn keys(&self) -> Box<dyn Iterator<Item = String>> {
        let (failed, blank) = (self.failed.clone(), self.blank.clone());
        blank.set(0);
        let name = self.path.display().to_string();
        let file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(e) => {
                *failed.borrow_mut() = Some(Fail::Failed(format!("{name}: {e}")));
                return Box::new(std::iter::empty());
            }
        };
        let lines = std::io::BufReader::new(file)
            .lines()
            .enumerate()
            // `lines()` reports invalid UTF-8 as an `InvalidData` error, which is what this parks:
            // the library takes `&str`, and a lossy conversion would index keys the file does not
            // hold.
            .map_while(move |(i, line)| match line {
                Ok(line) => Some(line),
                Err(e) => {
                    *failed.borrow_mut() = Some(Fail::Failed(format!("{name}:{}: {e}", i + 1)));
                    None
                }
            })
            .filter(move |line| {
                if line.is_empty() {
                    blank.set(blank.get() + 1);
                }
                !line.is_empty()
            });
        Box::new(lines)
    }
}

/// Build one index straight to `dest`, reading the file rather than holding it.
///
/// The builders publish atomically, but that is a promise against a crash: a source that fails
/// halfway ends their iterator and they finish a whole, short index over what they did read. So
/// the blob lands on a sibling name and is renamed into place only once the source is known to
/// have run to the end — whatever was at `dest` survives a failure.
fn stream_to_file(
    kind: Kind,
    src: &Source,
    dest: &Path,
    block: Option<DictLayout>,
    labels: bool,
) -> Result<usize, Fail> {
    let part = dest.with_file_name(format!(
        "{}.part.{}",
        dest.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let built = build_streamed(kind, src, &part, block, labels);
    let failed = src.failed.borrow_mut().take();
    let n = match (built, failed) {
        (Ok(n), None) => n,
        (built, failed) => {
            std::fs::remove_file(&part).ok();
            return Err(failed.unwrap_or_else(|| built.expect_err("a failure or an error")));
        }
    };
    std::fs::rename(&part, dest).map_err(|e| {
        std::fs::remove_file(&part).ok();
        Fail::Failed(format!("{}: {e}", dest.display()))
    })?;
    Ok(n)
}

fn build_streamed(
    kind: Kind,
    src: &Source,
    dest: &Path,
    block: Option<DictLayout>,
    labels: bool,
) -> Result<usize, Fail> {
    let n = match kind {
        Kind::String => StringIndex::build_to_file(src.keys(), dest)?,
        Kind::Dict => {
            let layout = block.unwrap_or_default().with_labels(labels);
            DictIndex::build_to_file_with(src.keys(), dest, layout)?
        }
        #[cfg(feature = "mph")]
        Kind::Compact => CompactHashIndex::build_bits_to_file(src.keys(), dest, 8)?,
        #[cfg(feature = "mph")]
        Kind::Closed => ClosedHashIndex::build_to_file(src.keys(), dest)?,
        #[cfg(all(feature = "mph", feature = "mmap"))]
        Kind::Perfect => PerfectHashIndex::build_to_file(dest, || src.keys())?,
        other => {
            return Err(Fail::Failed(format!(
                "{} has no streaming build in this configuration",
                other.name()
            )));
        }
    };
    Ok(n)
}

/// Build one index and save it, returning the distinct keys it holds.
fn build_and_save(
    kind: Kind,
    keys: &[String],
    dest: &Path,
    block: Option<DictLayout>,
    labels: bool,
    #[cfg_attr(not(feature = "mph"), allow(unused_variables))] sorted_ids: bool,
) -> Result<usize, Fail> {
    let layout = block.unwrap_or_default();
    let n = match kind {
        Kind::String => {
            let index = StringIndex::build(keys)?;
            index.save(dest)?;
            index.len()
        }
        Kind::Dict => {
            let index = DictIndex::build_with(keys, layout.with_labels(labels))?;
            index.save(dest)?;
            index.len()
        }
        Kind::DoubleArray => {
            let index = DoubleArrayIndex::build(keys)?;
            index.save(dest)?;
            index.len()
        }
        #[cfg(feature = "mph")]
        Kind::Hashed => {
            // No fingerprint, which is what `plan` prices `HashedDictIndex` at.
            let index = HashedDictIndex::from_dict(DictIndex::build_with(keys, layout)?, 0)?;
            index.save(dest)?;
            index.len()
        }
        #[cfg(feature = "mph")]
        Kind::Compact => {
            // One fingerprint byte, which is what `plan` prices `CompactHashIndex` at.
            let index = CompactHashIndex::build_bits(keys, 8)?;
            index.save(dest)?;
            index.len()
        }
        #[cfg(feature = "mph")]
        Kind::Closed => {
            let index = ClosedHashIndex::build(keys)?;
            index.save(dest)?;
            index.len()
        }
        #[cfg(feature = "mph")]
        Kind::Perfect => {
            // What `plan` prices the row at under `--ordered`.
            let options = lexindex::PerfectHashOptions::new().with_sorted_ids(sorted_ids);
            let index = PerfectHashIndex::build_with_options(keys, options)?;
            index.save(dest)?;
            index.len()
        }
        // `Kind` is `#[non_exhaustive]`, which binds only outside the crate that defines it, as
        // `cmd_dump` says of `BlobKind`.
        #[allow(unreachable_patterns)]
        other => {
            return Err(Fail::Failed(format!(
                "{} needs the `mph` feature, which this build does not have",
                other.name()
            )));
        }
    };
    Ok(n)
}

/// One key and the newline that ends it. A key that contains a line break cannot be written as a
/// line — a builder would read it back as two keys — so it is an error naming the id rather than a
/// dump that does not round-trip.
fn write_key(out: &mut dyn Write, key: &str, id: u64) -> Result<(), Fail> {
    if key.contains(['\n', '\r']) {
        return Err(Fail::Failed(format!(
            "id {id} holds a line break, which one key per line cannot carry"
        )));
    }
    writeln!(out, "{key}").map_err(io_fail)
}

/// The keys a blob holds, in id order, for the kinds that store them. The point is the round trip:
/// `lexindex dump old.blob | lexindex build - new.blob` rebuilds an index whose format this version
/// writes, which is the migration a refused format would otherwise need a special tool for.
fn cmd_dump(cmd: &Cmd, out: &mut dyn Write) -> Result<(), Fail> {
    let path = &cmd.positional[0];
    let info = lexindex::inspect_file(path).map_err(|e| Fail::Failed(format!("{path}: {e}")))?;
    let mut sink = std::io::BufWriter::new(out);
    let keyless = |what: &str| {
        Fail::Failed(format!(
            "{path}: a {what} stores no keys, so there is nothing to dump — keep the key list it \
             was built from, which is the only way across a format change"
        ))
    };
    match info.kind {
        BlobKind::StringIndex => {
            // A file named on a command line may be anyone's, and `dump` exists for old ones.
            for (key, id) in StringIndex::load_untrusted(path)?.iter() {
                write_key(&mut sink, &key, id)?;
            }
        }
        BlobKind::DictIndex => {
            for (key, id) in DictIndex::load(path)?.iter() {
                write_key(&mut sink, &key, id)?;
            }
        }
        #[cfg(feature = "mph")]
        BlobKind::HashedDictIndex => {
            for (key, id) in HashedDictIndex::load(path)?.dict().iter() {
                write_key(&mut sink, &key, id)?;
            }
        }
        #[cfg(feature = "mph")]
        BlobKind::PerfectHashIndex => {
            let index = PerfectHashIndex::load(path)?;
            if !index.options().key_lookup {
                return Err(Fail::Failed(format!(
                    "{path}: a PerfectHashIndex built without key lookup answers no id -> key, so \
                     it cannot be dumped; keep the key list it was built from"
                )));
            }
            for id in 0..index.len() as u32 {
                let key = index
                    .key(id)
                    .ok_or_else(|| Fail::Failed(format!("{path}: id {id} has no key")))?;
                write_key(&mut sink, key, u64::from(id))?;
            }
        }
        BlobKind::Overlay => dump_overlay(path, &info, &mut sink)?,
        BlobKind::CompactHashIndex => return Err(keyless("CompactHashIndex")),
        BlobKind::ClosedHashIndex => return Err(keyless("ClosedHashIndex")),
        BlobKind::Mphf => return Err(keyless("minimal perfect hash")),
        BlobKind::DoubleArrayIndex => {
            return Err(Fail::Failed(format!(
                "{path}: a DoubleArrayIndex answers no id -> key, so it cannot be dumped; keep the \
                 key list it was built from, which is the only way across a format change"
            )));
        }
        #[cfg(not(feature = "mph"))]
        other => {
            return Err(Fail::Failed(format!(
                "{path}: {other:?} needs the `mph` feature, which this build does not have"
            )));
        }
        // `BlobKind` is `#[non_exhaustive]`, which binds only outside the crate that defines it:
        // the binary needs this arm, and the Python extension, which compiles this file inside
        // that crate, sees the match as complete without it.
        #[cfg(feature = "mph")]
        #[allow(unreachable_patterns)]
        other => return Err(Fail::Failed(format!("{path}: cannot dump a {other:?}"))),
    }
    sink.flush().map_err(io_fail)
}

/// An overlay's live keys, through the loader its base tag names. The base type is a compile-time
/// parameter, so the tag in the header is what chooses the branch.
fn dump_overlay(path: &str, info: &BlobInfo, out: &mut dyn Write) -> Result<(), Fail> {
    let tag = info
        .overlay
        .as_ref()
        .map(|o| o.base_tag)
        .ok_or_else(|| Fail::Failed(format!("{path}: an overlay without a base tag")))?;
    let keys = if tag == <StringIndex as OverlayBase>::BASE_TAG {
        Overlay::<StringIndex>::load_with(path, StringIndex::from_untrusted_bytes)?.keys()
    } else {
        #[cfg(feature = "mph")]
        if tag == <PerfectHashIndex as OverlayBase>::BASE_TAG {
            Overlay::<PerfectHashIndex>::load_with(path, PerfectHashIndex::from_bytes)?.keys()
        } else {
            return Err(Fail::Failed(format!(
                "{path}: an overlay over a base tagged {tag} stores no keys of its own to dump"
            )));
        }
        #[cfg(not(feature = "mph"))]
        return Err(Fail::Failed(format!(
            "{path}: an overlay over a base tagged {tag} needs the `mph` feature, which this \
             build does not have"
        )));
    };
    for (id, key) in keys.iter().enumerate() {
        write_key(out, key, id as u64)?;
    }
    Ok(())
}

fn cmd_inspect(cmd: &Cmd, out: &mut dyn Write) -> Result<(), Fail> {
    let path = &cmd.positional[0];
    let info = lexindex::inspect_file(path).map_err(|e| Fail::Failed(format!("{path}: {e}")))?;
    let sections = || -> Result<Option<DictIndex>, Fail> {
        if !cmd.sections {
            return Ok(None);
        }
        if info.kind != BlobKind::DictIndex {
            return Err(Fail::Failed(format!(
                "{path}: --sections is a DictIndex's byte split, and this is a {:?}",
                info.kind
            )));
        }
        Ok(Some(DictIndex::load(path)?))
    };
    if cmd.json {
        // Refused before anything is printed: half a JSON object is not one.
        let sections = sections()?;
        let mut fields = vec![format!("\"path\":{}", json_str(path))];
        info_fields(&info, &mut fields);
        if let Some(index) = &sections {
            let (bytes, counts) = section_rows(index);
            let pairs: Vec<String> = bytes
                .iter()
                .chain(&counts)
                .map(|(name, v)| format!("\"{name}\":{v}"))
                .collect();
            fields.push(format!("\"sections\":{{{}}}", pairs.join(",")));
        }
        return writeln!(out, "{{{}}}", fields.join(",")).map_err(io_fail);
    }
    // The text prints what the header said before a refusal names the kind.
    print_info(&info, "", out)?;
    if let Some(index) = sections()? {
        print_sections(&index, out)?;
    }
    Ok(())
}

/// One `--sections` line: a section's name and its bytes, or a count's name and the count.
type Row = (&'static str, u64);

/// The byte split's sections, `total` last, then the three counts. One list, so that the text and
/// the JSON cannot name different sections.
fn section_rows(index: &DictIndex) -> ([Row; 16], [Row; 3]) {
    let s = index.sections();
    (
        [
            ("header", s.header),
            ("tables", s.tables),
            ("header_codes", s.header_codes),
            ("phrases", s.phrases),
            ("heads", s.heads),
            ("head_ends", s.head_ends),
            ("block_offsets", s.block_offsets),
            ("micro_offsets", s.micro_offsets),
            ("chars", s.chars),
            ("restart_headers", s.restart_headers),
            ("restart_wide", s.restart_wide),
            ("restart_codes", s.restart_codes),
            ("entry_headers", s.entry_headers),
            ("entry_wide", s.entry_wide),
            ("entry_codes", s.entry_codes),
            ("total", s.total()),
        ],
        [
            ("restarts", s.restarts),
            ("entries", s.entries),
            ("wide", s.wide),
        ],
    )
}

/// `text` as a JSON string. The format magic is read off a stranger's header, and a path may hold
/// any character, so a quote, a backslash and every control character are escaped.
fn json_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// [`print_info`]'s fields as JSON members, an absent one left out as it is there.
fn info_fields(info: &BlobInfo, fields: &mut Vec<String>) {
    fields.push(format!(
        "\"kind\":{}",
        json_str(&format!("{:?}", info.kind))
    ));
    fields.push(format!("\"format\":{}", json_str(&info.format)));
    fields.push(format!("\"bytes\":{}", info.bytes));
    for (name, field) in [
        ("keys", info.keys),
        ("fingerprint_bits", info.fingerprint_bits.map(u64::from)),
        ("mph_bytes", info.mph_bytes),
        ("arena_bytes", info.arena_bytes),
        ("side_entries", info.side_entries),
    ] {
        if let Some(v) = field {
            fields.push(format!("\"{name}\":{v}"));
        }
    }
    if let Some(o) = &info.overlay {
        let mut members = vec![
            format!("\"base_tag\":{}", o.base_tag),
            format!("\"additions\":{}", o.additions),
            format!("\"retired\":{}", o.retired),
        ];
        if let Some(base) = &o.base {
            let mut inner = Vec::new();
            info_fields(base, &mut inner);
            members.push(format!("\"base\":{{{}}}", inner.join(",")));
        }
        fields.push(format!("\"overlay\":{{{}}}", members.join(",")));
    }
}

/// Where a `DictIndex`'s bytes went: one line a section, with what it costs a key and what share
/// of the blob it is, since a section is only ever read against those two.
fn print_sections(index: &DictIndex, out: &mut dyn Write) -> Result<(), Fail> {
    let (bytes_rows, counts) = section_rows(index);
    let total = bytes_rows[bytes_rows.len() - 1].1;
    let keys = index.len().max(1) as f64;
    for (name, bytes) in bytes_rows {
        let share = if total == 0 {
            0.0
        } else {
            100.0 * bytes as f64 / total as f64
        };
        writeln!(
            out,
            "sections.{name}: {bytes} ({:.4} B/key, {share:.2} %)",
            bytes as f64 / keys
        )
        .map_err(io_fail)?;
    }
    for (name, count) in counts {
        writeln!(out, "sections.{name}: {count}").map_err(io_fail)?;
    }
    Ok(())
}

/// Every field the header gave, one per line. The optional ones are index-specific, so a field
/// absent for this kind is left out rather than printed empty.
fn print_info(info: &BlobInfo, prefix: &str, out: &mut dyn Write) -> Result<(), Fail> {
    writeln!(out, "{prefix}kind: {:?}", info.kind).map_err(io_fail)?;
    writeln!(out, "{prefix}format: {}", info.format).map_err(io_fail)?;
    writeln!(out, "{prefix}bytes: {}", info.bytes).map_err(io_fail)?;
    for (name, field) in [
        ("keys", info.keys),
        ("fingerprint_bits", info.fingerprint_bits.map(u64::from)),
        ("mph_bytes", info.mph_bytes),
        ("arena_bytes", info.arena_bytes),
        ("side_entries", info.side_entries),
    ] {
        if let Some(v) = field {
            writeln!(out, "{prefix}{name}: {v}").map_err(io_fail)?;
        }
    }
    if let Some(o) = &info.overlay {
        writeln!(out, "{prefix}overlay.base_tag: {}", o.base_tag).map_err(io_fail)?;
        writeln!(out, "{prefix}overlay.additions: {}", o.additions).map_err(io_fail)?;
        writeln!(out, "{prefix}overlay.retired: {}", o.retired).map_err(io_fail)?;
        if let Some(base) = &o.base {
            print_info(base, &format!("{prefix}base."), out)?;
        }
    }
    Ok(())
}

fn dispatch(
    args: &[String],
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Fail> {
    let (command, rest) = args
        .split_first()
        .ok_or_else(|| Fail::Usage("no subcommand".to_string()))?;
    // Asking for help wins wherever it is asked, so `lexindex plan --help` is the usage text on
    // stdout rather than a parse error on stderr.
    if command.as_str() == "help" || args.iter().any(|a| a == "--help" || a == "-h") {
        return write!(out, "{USAGE}").map_err(io_fail);
    }
    match command.as_str() {
        "--version" | "-V" => {
            writeln!(out, "lexindex {}", env!("CARGO_PKG_VERSION")).map_err(io_fail)
        }
        "plan" => cmd_plan(
            &parse(rest, Accepts::Needs, 1, "plan <keys-file> [needs]")?,
            stdin,
            out,
            err,
        ),
        "build" => cmd_build(
            &parse(
                rest,
                Accepts::NeedsAndIndex,
                2,
                "build <keys-file> <out-blob> [options]",
            )?,
            stdin,
            err,
        ),
        "inspect" => cmd_inspect(
            &parse(
                rest,
                Accepts::Sections,
                1,
                "inspect <blob> [--sections] [--json]",
            )?,
            out,
        ),
        "dump" => cmd_dump(&parse(rest, Accepts::Nothing, 1, "dump <blob>")?, out),
        other => Err(Fail::Usage(format!("no such subcommand `{other}`"))),
    }
}

/// The whole program bar the process: 0 on success, 2 when the command line is wrong, 1 when the
/// work is.
pub(crate) fn run(
    args: &[String],
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match dispatch(args, stdin, out, err) {
        Ok(()) => 0,
        Err(Fail::Usage(m)) => {
            let _ = writeln!(err, "lexindex: {m}\n\n{USAGE}");
            2
        }
        Err(Fail::Failed(m)) => {
            let _ = writeln!(err, "lexindex: {m}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A directory of this process's own, one per test, removed by the test that made it.
    fn tmpdir() -> std::path::PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lexindex-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Keys with a handful of shared prefixes and tails that share almost nothing.
    fn corpus(n: usize) -> String {
        let mut text = String::new();
        for i in 0..n {
            let mut h = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= h >> 29;
            text.push_str(&format!(
                "{}-{:012x}\n",
                ["ab", "abc", "b", "cde", "d", "ef", "g"][i % 7],
                h >> 16
            ));
        }
        text
    }

    /// `run` on borrowed strings: the exit code, stdout and stderr.
    fn go(args: &[&str], stdin: &str) -> (u8, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = stdin.as_bytes();
        let code = run(&args, &mut input, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    /// The names left in a directory, for asserting that a build cleaned up after itself.
    fn entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn keys_file(dir: &Path, text: &str) -> String {
        let path = dir.join("keys.txt");
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn no_arguments_is_a_usage_error_that_prints_the_usage() {
        let (code, out, err) = go(&[], "");
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(err.contains("no subcommand"), "{err}");
        assert!(err.contains("lexindex plan"), "{err}");
    }

    #[test]
    fn help_and_version_go_to_stdout() {
        for args in [
            vec!["help"],
            vec!["--help"],
            vec!["-h"],
            vec!["plan", "--help"],
            vec!["build", "keys", "out", "-h"],
        ] {
            let (code, out, err) = go(&args, "");
            assert_eq!((code, err.as_str()), (0, ""), "{args:?}");
            assert!(out.contains("lexindex inspect <blob>"), "{out}");
        }
        for flag in ["--version", "-V"] {
            let (code, out, _) = go(&[flag], "");
            assert_eq!(code, 0);
            assert_eq!(out, format!("lexindex {}\n", env!("CARGO_PKG_VERSION")));
        }
    }

    #[test]
    fn what_is_not_a_subcommand_an_option_or_a_value_is_refused() {
        for (args, message) in [
            (vec!["explain", "k"], "no such subcommand `explain`"),
            (vec!["plan"], "expected `lexindex plan"),
            (vec!["plan", "a", "b"], "expected `lexindex plan"),
            (vec!["plan", "k", "--wat"], "no such option `--wat`"),
            (vec!["plan", "k", "--index", "dict"], "no such option"),
            (vec!["inspect", "k", "--exact"], "no such option `--exact`"),
            (vec!["build", "k", "o", "--index"], "--index needs a value"),
            (vec!["build", "k", "o", "--block"], "--block needs a value"),
            (
                vec!["build", "k", "o", "--index", "trie"],
                "no such index `trie`",
            ),
            (vec!["build", "k", "o", "--block=huge"], "neither a number"),
            (
                vec!["build", "k", "o", "--index=dict", "--block=0"],
                "outside 1..=1024",
            ),
            (
                vec!["build", "k", "o", "--index=dict", "--block=1025"],
                "outside 1..=1024",
            ),
            (
                vec!["build", "k", "o", "--block=64"],
                "--block is the DictIndex block size",
            ),
            (
                vec!["build", "k", "o", "--index=string", "--block=64"],
                "--block is the DictIndex block size",
            ),
            (
                vec!["build", "k", "o", "--labels"],
                "--labels is a DictIndex layout",
            ),
            (
                vec!["build", "k", "o", "--index=string", "--labels"],
                "--labels is a DictIndex layout",
            ),
            (vec!["plan", "k", "--labels"], "no such option `--labels`"),
        ] {
            let (code, out, err) = go(&args, "");
            assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
            assert!(err.contains(message), "{args:?}: {err}");
        }
    }

    #[test]
    fn plan_prints_the_ladder_and_marks_the_winner() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(400));
        let (code, out, err) = go(&["plan", &keys, "--prefix", "--reverse"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.starts_with("400 keys, mean length"), "{out}");
        assert!(out.contains("DictIndex"), "{out}");
        assert!(out.contains('*'), "the chosen line is marked: {out}");
        // `--fuzzy` leaves exactly one candidate, so the ladder is one line under the shape —
        // and one under that, the line saying the nanoseconds are modelled.
        let (code, out, _) = go(&["plan", &keys, "--fuzzy"], "");
        assert_eq!(code, 0);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.contains("StringIndex"), "{out}");
        // The remaining needs parse and narrow nothing that is not already covered.
        let (code, _, _) = go(&["plan", &keys, "--ordered"], "");
        assert_eq!(code, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The ladder ranks for what it was asked to rank for, and says which that was.
    #[test]
    fn objective_reorders_the_ladder_and_is_named_on_it() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(400));
        let mut first = Vec::new();
        for (name, word) in [
            ("memory", "ranked by size"),
            ("latency", "ranked by latency"),
            ("balanced", "ranked by balance"),
        ] {
            let (code, out, err) = go(&["plan", &keys, "--reverse", "--objective", name], "");
            assert_eq!((code, err.as_str()), (0, ""), "{name}");
            assert!(out.lines().next().unwrap().ends_with(word), "{out}");
            assert!(out.contains(" ns  "), "{out}");
            first.push(
                out.lines()
                    .nth(1)
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string(),
            );
        }
        if cfg!(feature = "mph") {
            assert_ne!(first[0], first[1], "size and latency picked the same index");
        }
        // And it reaches the build, which asks the same ladder.
        let blob = dir.join("out.bin");
        let (code, _, err) = go(
            &[
                "build",
                &keys,
                blob.to_str().unwrap(),
                "--objective",
                "latency",
            ],
            "",
        );
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("ranked by latency"), "{err}");
        for bad in ["", "fast", "size"] {
            let (code, _, err) = go(&["plan", &keys, "--objective", bad], "");
            assert_eq!(
                (code, err.contains("--objective")),
                (2, true),
                "{bad}: {err}"
            );
        }
        // `inspect` and `dump` rank nothing.
        let (code, _, err) = go(
            &["dump", blob.to_str().unwrap(), "--objective", "memory"],
            "",
        );
        assert_eq!((code, err.contains("--objective")), (2, true), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A workload on the command line is the library's, spelled `op=weight`.
    #[test]
    fn a_workload_objective_parses_and_ranks() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(400));
        let ladder = |spec: &str| {
            let (code, out, err) = go(&["plan", &keys, "--objective", spec], "");
            assert_eq!((code, err.as_str()), (0, ""), "{spec}");
            out
        };
        let first = |out: &str| {
            out.lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_string()
        };
        let out = ladder("common_prefix=9,hits=1");
        assert!(
            out.lines()
                .next()
                .unwrap()
                .ends_with("ranked by workload (hits 1, common_prefix 9)"),
            "{out}"
        );
        assert_eq!(first(&out), "StringIndex", "{out}");
        assert_eq!(first(&ladder("prefix=9,hits=1")), "DictIndex");
        let every =
            ladder("hits=1,misses=2,reverse=3,prefix=4,common_prefix=5,longest_prefix=6,batch=64");
        assert!(
            every.lines().next().unwrap().ends_with(
                "ranked by workload (hits 1, misses 2, reverse 3, prefix 4, common_prefix 5, \
                 longest_prefix 6, batch 64)"
            ),
            "{every}"
        );
        // Only a question the two hashes cannot answer rules them out; hits alone leave it to the
        // implied --exact, and the note says so — in a build that has the two at all.
        let (code, _, err) = go(&["plan", &keys, "--objective", "hits=9,misses=1"], "");
        assert_eq!(
            (code, err.contains("excluded: needs exact")),
            (0, cfg!(feature = "mph")),
            "{err}"
        );
        for bad in [
            "hits",
            "hits=",
            "hits=-1",
            "bogus=1",
            "batch=99999999999",
            "hits=1,",
            "=1",
        ] {
            let (code, _, err) = go(&["plan", &keys, "--objective", bad], "");
            assert_eq!(
                (code, err.contains("--objective")),
                (2, true),
                "{bad}: {err}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dash_reads_standard_input_and_empty_lines_are_reported() {
        let (code, out, err) = go(&["plan", "-"], "b\n\na\n\n\nc\n");
        assert_eq!(code, 0);
        assert!(out.starts_with("3 keys,"), "{out}");
        // The count is the first thing on stderr; with no needs given, the open-vocabulary
        // default explains itself underneath — where there is a probabilistic index to leave out.
        assert!(err.starts_with("-: 3 empty lines skipped\n"), "{err}");
        assert_eq!(
            err.contains("excluded: needs exact"),
            cfg!(feature = "mph"),
            "{err}"
        );
    }

    #[test]
    fn a_keys_file_that_is_missing_or_not_utf8_fails_and_says_which_line() {
        let dir = tmpdir();
        let missing = dir.join("nope.txt");
        let (code, _, err) = go(&["plan", missing.to_str().unwrap()], "");
        assert_eq!(code, 1);
        assert!(err.contains("nope.txt:"), "{err}");
        let path = dir.join("bad.txt");
        std::fs::write(&path, b"ok\nfine\n\xff\xfe\n").unwrap();
        let (code, _, err) = go(&["plan", path.to_str().unwrap()], "");
        assert_eq!(code, 1);
        assert!(
            err.contains("bad.txt:3:"),
            "the failing line is named: {err}"
        );
        assert!(err.contains("UTF-8"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The ladder prices every `DictIndex` block, marks one, and `--index auto` builds *that*
    /// block. Below the sample every estimate is a real build, so the blob is the quoted size to
    /// the byte — which is the whole point of quoting it.
    #[test]
    fn an_auto_build_writes_the_block_the_ladder_named() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(3_000));
        let blob = dir.join("auto.bin");
        let dest = blob.to_str().unwrap();
        let (code, out, err) = go(
            &["build", keys.as_str(), dest, "--ordered", "--reverse"],
            "",
        );
        assert_eq!((code, out.as_str()), (0, ""), "{err}");
        let marked: Vec<&str> = err.lines().filter(|l| l.starts_with('*')).collect();
        assert_eq!(marked.len(), 1, "one winner: {err}");
        assert_eq!(
            err.lines()
                .filter(|l| l.contains(" DictIndex") && l.contains("at block "))
                .count(),
            3,
            "one row a priced block: {err}"
        );
        let won = marked[0];
        assert!(
            won.contains("DictIndex") && won.contains("at block "),
            "{err}"
        );
        let quoted: u64 = won.split_whitespace().nth(2).unwrap().parse().unwrap();
        assert_eq!(
            std::fs::metadata(&blob).unwrap().len(),
            quoted,
            "the blob is the line that was marked: {err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `--index auto` may pick either kind that has no streaming build, and the blob is the kind the
    /// ladder marked.
    #[test]
    fn auto_can_pick_a_hashed_dictionary_and_a_double_array() {
        let dir = tmpdir();
        let words = keys_file(&dir, &corpus(2_000));
        // A double array's walk beats the transducer on short keys only, as on the `numeric`
        // corpus: six-digit ids.
        let ids = dir.join("ids.txt");
        let text: String = (0..2_000)
            .map(|i| format!("{}\n", 100_000 + 2 * i))
            .collect();
        std::fs::write(&ids, text).unwrap();
        let ids = ids.to_str().unwrap().to_string();
        let asked: [(&str, &str, &[&str]); 2] = [
            (
                "DoubleArrayIndex",
                &ids,
                &["--common-prefix", "--objective", "latency"],
            ),
            (
                "HashedDictIndex",
                &words,
                &[
                    "--closed-vocabulary",
                    "--reverse",
                    "--prefix",
                    "--objective",
                    "latency",
                ],
            ),
        ];
        for (name, keys, needs) in asked {
            if name == "HashedDictIndex" && !cfg!(feature = "mph") {
                continue;
            }
            let blob = dir.join(format!("{name}.bin"));
            let mut args = vec!["build", keys, blob.to_str().unwrap()];
            args.extend_from_slice(needs);
            let (code, _, err) = go(&args, "");
            assert_eq!(code, 0, "{err}");
            let won = err.lines().find(|l| l.starts_with('*')).unwrap();
            assert!(won.contains(name), "{err}");
            assert!(err.contains(&format!(": {name} over ")), "{err}");
            let (code, out, err) = go(&["inspect", blob.to_str().unwrap()], "");
            assert_eq!(code, 0, "{err}");
            assert!(out.contains(name), "{out}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The streaming route writes the blob the in-memory one writes, byte for byte, for every
    /// index that has one — which is what makes `--stream` a memory setting and not a format.
    #[test]
    fn a_streamed_build_writes_the_blob_the_in_memory_one_does() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(2_000));
        for (index, kind, block) in named_indexes() {
            let mut written = Vec::new();
            for mode in ["never", "always"] {
                let blob = dir.join(format!("{index}-{mode}.bin"));
                let dest = blob.to_str().unwrap();
                let mut args = vec!["build", keys.as_str(), dest, "--index", index];
                args.extend(block.iter().copied());
                args.extend(["--stream", mode]);
                let (code, out, err) = go(&args, "");
                assert_eq!((code, out.as_str()), (0, ""), "{index} {mode}: {err}");
                assert!(
                    err.contains(&format!("wrote {dest}: {kind} over 2000 keys")),
                    "{index} {mode}: {err}"
                );
                written.push(std::fs::read(&blob).unwrap());
            }
            assert!(written[0] == written[1], "{index}: the blobs differ");
            assert_eq!(
                entries(&dir)
                    .iter()
                    .filter(|e| e.contains(".part."))
                    .count(),
                0
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A source that goes bad halfway is an error naming the line, and what was already at the
    /// destination is still there: the streaming builders would otherwise publish a whole index
    /// over the part of the file they managed to read.
    #[test]
    fn a_streamed_build_over_a_broken_file_publishes_nothing() {
        let dir = tmpdir();
        let path = dir.join("broken.txt");
        let mut bytes = corpus(500).into_bytes();
        bytes.extend_from_slice(b"good\n\xff\xfe not utf-8\nmore\n");
        std::fs::write(&path, &bytes).unwrap();
        let blob = dir.join("out.bin");
        std::fs::write(&blob, b"the previous index").unwrap();
        let (code, out, err) = go(
            &[
                "build",
                path.to_str().unwrap(),
                blob.to_str().unwrap(),
                "--index",
                "string",
                "--stream",
                "always",
            ],
            "",
        );
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("broken.txt:502"), "{err}");
        assert_eq!(std::fs::read(&blob).unwrap(), b"the previous index");
        assert_eq!(
            entries(&dir)
                .iter()
                .filter(|e| e.contains(".part."))
                .count(),
            0
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Standard input cannot be rewound, so it is built in memory whatever `--stream` says, and
    /// the empty lines are still counted on the streaming path.
    #[test]
    fn stream_skips_standard_input_and_still_counts_blank_lines() {
        let dir = tmpdir();
        let keys = keys_file(&dir, "alpha\n\nbeta\n\ngamma\n");
        let blob = dir.join("out.bin");
        let dest = blob.to_str().unwrap();
        let (code, _, err) = go(
            &[
                "build",
                keys.as_str(),
                dest,
                "--index",
                "string",
                "--stream",
                "always",
            ],
            "",
        );
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("2 empty lines skipped"), "{err}");
        assert!(err.contains("over 3 keys"), "{err}");
        let piped = dir.join("piped.bin");
        let (code, _, err) = go(
            &[
                "build",
                "-",
                piped.to_str().unwrap(),
                "--index",
                "string",
                "--stream",
                "always",
            ],
            "alpha\n\nbeta\n\ngamma\n",
        );
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            std::fs::read(&blob).unwrap(),
            std::fs::read(&piped).unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `--index auto` has to price the corpus, so it says why it is reading a file it could
    /// otherwise have streamed.
    #[test]
    fn auto_over_a_large_file_streams_what_it_ranked() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(300));
        let blob = dir.join("out.bin");
        let (code, _, err) = go(
            &[
                "build",
                keys.as_str(),
                blob.to_str().unwrap(),
                "--stream",
                "always",
            ],
            "",
        );
        assert_eq!(code, 0, "{err}");
        // It used to read the file in and say why: pricing a corpus meant holding it. `plan_file`
        // prices it without, so a ranked build streams like a named one.
        assert!(!err.contains("prices the corpus"), "{err}");
        let marked: Vec<&str> = err.lines().filter(|l| l.starts_with('*')).collect();
        assert_eq!(marked.len(), 1, "the ladder is still printed: {err}");
        let quoted: u64 = marked[0]
            .split_whitespace()
            .nth(2)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            std::fs::metadata(&blob).unwrap().len(),
            quoted,
            "the streamed blob is the line that was marked: {err}"
        );
        assert_eq!(
            entries(&dir)
                .iter()
                .filter(|e| e.contains(".part."))
                .count(),
            0
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stream_takes_a_mode_or_a_size_and_nothing_else() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(50));
        let blob = dir.join("out.bin");
        let dest = blob.to_str().unwrap();
        for size in ["0", "1000", "512M", "4G", "8k"] {
            let (code, _, err) = go(
                &[
                    "build",
                    keys.as_str(),
                    dest,
                    "--index",
                    "string",
                    "--stream",
                    size,
                ],
                "",
            );
            assert_eq!(code, 0, "{size}: {err}");
        }
        for bad in ["", "512MB", "-1", "lots", "4E"] {
            let (code, _, err) = go(
                &[
                    "build",
                    keys.as_str(),
                    dest,
                    "--index",
                    "string",
                    "--stream",
                    bad,
                ],
                "",
            );
            assert_eq!(code, 2, "{bad}: {err}");
            assert!(err.contains("--stream"), "{bad}: {err}");
        }
        for cmd in [
            vec!["plan", keys.as_str(), "--stream", "always"],
            vec!["inspect", dest, "--stream", "always"],
            vec!["dump", dest, "--stream", "always"],
        ] {
            let (code, _, err) = go(&cmd, "");
            assert_eq!((code, err.contains("--stream")), (2, true), "{err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn build_writes_a_blob_that_inspect_reads_back() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(300));
        for (index, kind, block) in named_indexes() {
            let blob = dir.join(format!("{index}.bin"));
            let dest = blob.to_str().unwrap();
            let mut args = vec!["build", keys.as_str(), dest, "--index", index];
            args.extend(block);
            let (code, out, err) = go(&args, "");
            assert_eq!((code, out.as_str()), (0, ""), "{index}: {err}");
            assert!(
                err.contains(&format!("wrote {dest}: {kind} over 300 keys")),
                "{err}"
            );
            assert!(err.contains("B/key)"), "{err}");
            let (code, out, err) = go(&["inspect", dest], "");
            assert_eq!((code, err.as_str()), (0, ""), "{index}");
            assert!(out.contains(&format!("kind: {kind}\n")), "{index}: {out}");
            assert!(out.contains("keys: 300\n"), "{index}: {out}");
            assert!(out.contains("bytes: "), "{index}: {out}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every `--index` name this build can serve, with the `BlobKind` it writes.
    fn named_indexes() -> Vec<(&'static str, &'static str, Vec<&'static str>)> {
        let mut all = vec![
            ("dict", "DictIndex", vec![]),
            ("dict", "DictIndex", vec!["--block", "fast"]),
            ("dict", "DictIndex", vec!["--block=balanced"]),
            ("dict", "DictIndex", vec!["--block", "compact"]),
            ("dict", "DictIndex", vec!["--block", "64"]),
            ("dict", "DictIndex", vec!["--block=compact", "--labels"]),
            ("string", "StringIndex", vec![]),
            ("double-array", "DoubleArrayIndex", vec![]),
        ];
        if cfg!(feature = "mph") {
            all.extend([
                ("hashed", "HashedDictIndex", vec![]),
                ("compact", "CompactHashIndex", vec![]),
                ("closed", "ClosedHashIndex", vec![]),
                ("perfect", "PerfectHashIndex", vec![]),
            ]);
        }
        all
    }

    #[cfg(not(feature = "mph"))]
    #[test]
    fn an_index_this_build_does_not_have_says_so() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(50));
        let dest = dir.join("out.bin");
        for index in ["compact", "hashed"] {
            let (code, _, err) = go(
                &["build", &keys, dest.to_str().unwrap(), "--index", index],
                "",
            );
            assert_eq!(code, 1);
            assert!(err.contains("needs the `mph` feature"), "{err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_named_block_builds_the_whole_of_its_layout() {
        let dir = tmpdir();
        let text = corpus(2_000);
        let keys = keys_file(&dir, &text);
        let dest = dir.join("fast.bin");
        let (code, _, err) = go(
            &[
                "build",
                &keys,
                dest.to_str().unwrap(),
                "--index",
                "dict",
                "--block",
                "fast",
            ],
            "",
        );
        assert_eq!(code, 0, "{err}");
        let want = DictIndex::build_with(text.lines(), DictProfile::Fast.layout()).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), want.to_bytes());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_prints_the_ladder_it_chose_from_and_builds_the_winner() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(300));
        let dest = dir.join("auto.bin");
        let out_path = dest.to_str().unwrap();
        // `--reverse --prefix` leaves the ordered indexes, and the ladder names them.
        let (code, out, err) = go(&["build", &keys, out_path, "--reverse", "--prefix"], "");
        assert_eq!((code, out.as_str()), (0, ""), "{err}");
        assert!(err.contains("300 keys, mean length"), "{err}");
        assert!(err.contains("StringIndex"), "{err}");
        let chosen = lexindex::inspect_file(&dest).unwrap();
        assert!(
            err.contains(&format!(
                "wrote {out_path}: {:?} over 300 keys",
                chosen.kind
            )),
            "the summary names what was written: {err}"
        );
        // The default `--index auto` with no needs is the same path over every candidate.
        let (code, _, err) = go(&["build", &keys, out_path], "");
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("wrote "), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inspect_reports_an_overlays_own_fields_and_its_base() {
        let dir = tmpdir();
        let dest = dir.join("overlay.bin");
        let mut overlay = lexindex::Overlay::new(StringIndex::build(["a", "b"]).unwrap());
        overlay.add("c");
        assert!(overlay.remove("a"));
        overlay.save(&dest).unwrap();
        let (code, out, err) = go(&["inspect", dest.to_str().unwrap()], "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("kind: Overlay\n"), "{out}");
        assert!(out.contains("overlay.additions: 1\n"), "{out}");
        assert!(out.contains("overlay.retired: 1\n"), "{out}");
        assert!(out.contains("base.kind: StringIndex\n"), "{out}");
        assert!(out.contains("base.keys: 2\n"), "{out}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dump_reads_back_the_keys_every_kind_that_stores_them_holds() {
        let dir = tmpdir();
        let text = corpus(300);
        let keys = keys_file(&dir, &text);
        let mut sorted: Vec<&str> = text.lines().collect();
        sorted.sort_unstable();
        for (index, _kind, block) in named_indexes() {
            let blob = dir.join(format!("dump-{index}-{}.bin", block.len()));
            let dest = blob.to_str().unwrap();
            let mut args = vec!["build", keys.as_str(), dest, "--index", index];
            args.extend(block.iter().copied());
            assert_eq!(go(&args, "").0, 0, "{index}");
            let (code, out, err) = go(&["dump", dest], "");
            if matches!(index, "compact" | "closed") {
                assert_eq!((code, out.as_str()), (1, ""), "{index}");
                assert!(err.contains("stores no keys"), "{index}: {err}");
                assert!(err.contains("keep the key list"), "{index}: {err}");
                continue;
            }
            if index == "double-array" {
                assert_eq!((code, out.as_str()), (1, ""), "{index}");
                assert!(err.contains("cannot be dumped"), "{index}: {err}");
                continue;
            }
            assert_eq!((code, err.as_str()), (0, ""), "{index}");
            let dumped: Vec<&str> = out.lines().collect();
            assert_eq!(dumped.len(), 300, "{index}");
            // An ordered index dumps in sorted order; the perfect hash dumps in its own id order,
            // and only the set is promised there.
            if matches!(index, "dict" | "string") {
                assert_eq!(dumped, sorted, "{index}");
            } else {
                let mut seen = dumped.clone();
                seen.sort_unstable();
                assert_eq!(seen, sorted, "{index}");
            }
            // The round trip is the point: rebuilding from the dump gives the same blob back.
            let again = dir.join(format!("again-{index}-{}.bin", block.len()));
            let back = again.to_str().unwrap();
            let mut args = vec!["build", "-", back, "--index", index];
            args.extend(block.iter().copied());
            assert_eq!(go(&args, &out).0, 0, "{index}");
            assert_eq!(
                std::fs::read(&blob).unwrap(),
                std::fs::read(&again).unwrap(),
                "{index}: dump | build did not reproduce the blob"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `--ordered` makes the perfect hash number its keys in sorted order, which `plan` priced:
    /// streamed or not, the blob is the one the library writes, and it dumps sorted. One built
    /// without its id -> key table is refused by name.
    #[cfg(feature = "mph")]
    #[test]
    fn an_ordered_perfect_hash_has_sorted_ids() {
        let dir = tmpdir();
        let text = corpus(300);
        let keys = keys_file(&dir, &text);
        let mut sorted: Vec<&str> = text.lines().collect();
        sorted.sort_unstable();
        let options = lexindex::PerfectHashOptions::new().with_sorted_ids(true);
        let want = PerfectHashIndex::build_with_options(&sorted, options)
            .unwrap()
            .to_bytes()
            .unwrap();
        for stream in ["never", "always"] {
            let blob = dir.join(format!("ordered-{stream}.bmp"));
            let dest = blob.to_str().unwrap();
            let args = [
                "build",
                &keys,
                dest,
                "--index",
                "perfect",
                "--ordered",
                "--stream",
                stream,
            ];
            let (code, _, err) = go(&args, "");
            assert_eq!(code, 0, "{err}");
            assert_eq!(std::fs::read(&blob).unwrap(), want, "{stream}");
            let (code, out, err) = go(&["dump", dest], "");
            assert_eq!(code, 0, "{err}");
            assert_eq!(out.lines().collect::<Vec<_>>(), sorted);
        }
        let blob = dir.join("keyless.bmp");
        PerfectHashIndex::build_with_options(&sorted, options.with_key_lookup(false))
            .unwrap()
            .save(&blob)
            .unwrap();
        let (code, out, err) = go(&["dump", blob.to_str().unwrap()], "");
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("without key lookup"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dump_walks_an_overlay_in_id_order_and_skips_what_was_retired() {
        let dir = tmpdir();
        let dest = dir.join("overlay.bin");
        let mut overlay = lexindex::Overlay::new(StringIndex::build(["a", "b"]).unwrap());
        overlay.add("c");
        assert!(overlay.remove("a"));
        overlay.save(&dest).unwrap();
        let (code, out, err) = go(&["dump", dest.to_str().unwrap()], "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out, "b\nc\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `dump` is 4.x's way off a 4.x blob; this version's says so rather than calling it corrupt.
    #[test]
    fn dump_names_the_way_off_a_4x_blob() {
        let data = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/");
        let perfect = format!("{data}golden-4.0.0-perfect.bmp");
        let (code, _, err) = go(&["dump", &perfect], "");
        assert_ne!(code, 0);
        assert!(
            err.contains("lexindex dump") && err.contains("lexindex build"),
            "{err}"
        );
        let compact = format!("{data}golden-4.0.0-compact.bch");
        let (code, _, err) = go(&["dump", &compact], "");
        assert_ne!(code, 0);
        assert!(err.contains("corpus"), "{err}");
    }

    /// A `HashedDictIndex` dumps its dictionary, and `inspect` names it; `build` does not write
    /// one, so the blob comes from the library.
    #[cfg(feature = "mph")]
    #[test]
    fn dump_and_inspect_read_a_hashed_dict_index() {
        let dir = tmpdir();
        let dest = dir.join("hashed.bhd");
        let dict = DictIndex::build(["pear", "apple", "fig"]).unwrap();
        HashedDictIndex::from_dict(dict, 8)
            .unwrap()
            .save(&dest)
            .unwrap();
        let (code, out, err) = go(&["dump", dest.to_str().unwrap()], "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out, "apple\nfig\npear\n");
        let (code, out, err) = go(&["inspect", dest.to_str().unwrap()], "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("kind: HashedDictIndex\n"), "{out}");
        assert!(out.contains("keys: 3\n"), "{out}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dump_refuses_a_crafted_transducer_instead_of_panicking() {
        for name in ["panicking-1.0.0-string.bix", "panicking-1.0.0-overlay.ovl"] {
            let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
            let (code, out, err) = go(&["dump", path.as_str()], "");
            assert_eq!((code, out.as_str()), (1, ""), "{name}: {err}");
            assert!(err.contains("fst node"), "{name}: {err}");
        }
    }

    #[test]
    fn dump_refuses_what_is_not_a_blob_and_takes_no_options() {
        let dir = tmpdir();
        let path = dir.join("junk.bin");
        std::fs::write(&path, b"not a blob at all").unwrap();
        let (code, out, err) = go(&["dump", path.to_str().unwrap()], "");
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("junk.bin: format error"), "{err}");
        let (code, _, err) = go(&["dump", path.to_str().unwrap(), "--exact"], "");
        assert_eq!(code, 2);
        assert!(err.contains("no such option `--exact`"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_assumes_an_open_vocabulary_until_told_otherwise() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(500));
        // The ladder leaves the two probabilistic indexes out, and says so on stderr.
        let (code, out, err) = go(&["plan", keys.as_str()], "");
        assert_eq!(code, 0);
        assert!(!out.contains("ClosedHashIndex"), "{out}");
        assert!(!out.contains("CompactHashIndex"), "{out}");
        // So `auto` cannot build one by default, whatever the corpus makes cheapest.
        let blob = dir.join("auto.bin");
        let dest = blob.to_str().unwrap();
        assert_eq!(go(&["build", keys.as_str(), dest], "").0, 0);
        assert_ne!(&std::fs::read(&blob).unwrap()[..4], b"BCL3");
        let (_, out, _) = go(&["inspect", dest], "");
        assert!(out.contains("kind: DictIndex\n"), "{out}");
        if !cfg!(feature = "mph") {
            // Without `mph` there is no probabilistic index to leave out, so nothing is explained.
            assert!(!err.contains("excluded"), "{err}");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        assert!(err.contains("excluded: needs exact"), "{err}");
        assert!(err.contains("--closed-vocabulary"), "{err}");

        // With the flag they are ranked with the rest, and `auto` picks the smallest again.
        let (code, out, err) = go(&["plan", keys.as_str(), "--closed-vocabulary"], "");
        assert_eq!(code, 0);
        assert!(out.contains("* ClosedHashIndex"), "{out}");
        assert!(!err.contains("excluded"), "{err}");
        let open = dir.join("closed.bin");
        let dest = open.to_str().unwrap();
        assert_eq!(
            go(&["build", keys.as_str(), dest, "--closed-vocabulary"], "").0,
            0
        );
        assert_eq!(&std::fs::read(&open).unwrap()[..4], b"BCL3");

        // Asking for one by name builds it whatever the needs would have said.
        let named = dir.join("named.bin");
        let dest = named.to_str().unwrap();
        let (code, _, err) = go(&["build", keys.as_str(), dest, "--index", "closed"], "");
        assert_eq!(code, 0, "{err}");
        assert_eq!(&std::fs::read(&named).unwrap()[..4], b"BCL3");
        // No ladder was printed, so there is nothing to explain.
        assert!(!err.contains("excluded"), "{err}");

        // The default has no spelling of its own, so a flag cannot disagree with `--closed-vocabulary`.
        let (code, _, err) = go(&["plan", keys.as_str(), "--exact"], "");
        assert_eq!(code, 2);
        assert!(err.contains("no such option `--exact`"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inspect_sections_accounts_for_every_byte_of_a_dict_blob() {
        let dir = tmpdir();
        let text = corpus(2_000);
        let keys = keys_file(&dir, &text);
        let blob = dir.join("sections.bin");
        let dest = blob.to_str().unwrap();
        assert_eq!(
            go(&["build", keys.as_str(), dest, "--index", "dict"], "").0,
            0
        );
        let (code, out, err) = go(&["inspect", dest, "--sections"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        // The header block is still printed, and the split comes after it.
        assert!(out.contains("kind: DictIndex\n"), "{out}");
        let of = |name: &str| -> u64 {
            let at = out
                .find(&format!("sections.{name}: "))
                .unwrap_or_else(|| panic!("no {name} in {out}"));
            let rest = &out[at + name.len() + 11..];
            rest[..rest.find([' ', '\n']).unwrap()].parse().unwrap()
        };
        let parts = [
            "header",
            "tables",
            "header_codes",
            "phrases",
            "heads",
            "head_ends",
            "block_offsets",
            "micro_offsets",
            "chars",
            "restart_headers",
            "restart_wide",
            "restart_codes",
            "entry_headers",
            "entry_wide",
            "entry_codes",
        ];
        let sum: u64 = parts.iter().map(|p| of(p)).sum();
        assert_eq!(sum, of("total"), "{out}");
        assert_eq!(sum, std::fs::metadata(&blob).unwrap().len(), "{out}");
        // Every key is a head, a restart or an entry, and the blob says how many keys it holds.
        let keys_held: u64 = {
            let at = out.find("keys: ").unwrap();
            let rest = &out[at + 6..];
            rest[..rest.find('\n').unwrap()].parse().unwrap()
        };
        let blocks = keys_held.div_ceil(256);
        assert_eq!(blocks + of("restarts") + of("entries"), keys_held, "{out}");
        assert!(out.contains(" B/key, "), "the split is read per key: {out}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inspect_json_is_one_line_of_the_same_fields() {
        let dir = tmpdir();
        let keys = keys_file(&dir, &corpus(500));
        let blob = dir.join("json.bin");
        let dest = blob.to_str().unwrap();
        assert_eq!(
            go(&["build", keys.as_str(), dest, "--index", "dict"], "").0,
            0
        );
        let info = lexindex::inspect_file(&blob).unwrap();
        let (code, out, err) = go(&["inspect", dest, "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        // A field the kind does not have -- a fingerprint, a perfect hash -- is left out.
        let want = format!(
            "{{\"path\":{},\"kind\":\"DictIndex\",\"format\":\"{}\",\"bytes\":{},\
             \"keys\":500,\"arena_bytes\":{}}}\n",
            json_str(dest),
            info.format,
            info.bytes,
            info.arena_bytes.unwrap(),
        );
        assert_eq!(out, want);
        // Without the flag the text is what it was.
        let (code, text, _) = go(&["inspect", dest], "");
        assert_eq!(code, 0);
        assert!(text.starts_with("kind: DictIndex\n"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inspect_json_nests_an_overlays_base_and_carries_the_sections() {
        let dir = tmpdir();
        let dest = dir.join("overlay.bin");
        let mut overlay = lexindex::Overlay::new(StringIndex::build(["a", "b"]).unwrap());
        overlay.add("c");
        assert!(overlay.remove("a"));
        overlay.save(&dest).unwrap();
        let (code, out, err) = go(&["inspect", dest.to_str().unwrap(), "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        let tag = <StringIndex as OverlayBase>::BASE_TAG;
        let nested = format!(
            "\"overlay\":{{\"base_tag\":{tag},\"additions\":1,\"retired\":1,\
             \"base\":{{\"kind\":\"StringIndex\""
        );
        assert!(out.contains(&nested), "{out}");
        assert_eq!(out.lines().count(), 1, "{out}");

        let keys = keys_file(&dir, &corpus(2_000));
        let blob = dir.join("sections.bin");
        let dict = blob.to_str().unwrap();
        assert_eq!(
            go(&["build", keys.as_str(), dict, "--index", "dict"], "").0,
            0
        );
        let (code, out, err) = go(&["inspect", dict, "--sections", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        let size = std::fs::metadata(&blob).unwrap().len();
        assert!(
            out.contains(&format!(",\"total\":{size},\"restarts\":")),
            "{out}"
        );
        assert!(
            out.starts_with("{\"path\":") && out.ends_with("}}\n"),
            "{out}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_strings_escape_what_json_requires_and_keep_the_rest() {
        assert_eq!(json_str("BDX4"), "\"BDX4\"");
        assert_eq!(
            json_str("a\"b\\c\nd\te\u{1}f"),
            "\"a\\\"b\\\\c\\nd\\te\\u0001f\""
        );
        assert_eq!(json_str("путь/北京.bin"), "\"путь/北京.bin\"");
    }

    #[test]
    fn inspect_sections_refuses_a_blob_that_is_not_a_dict_and_dump_refuses_the_flag() {
        let dir = tmpdir();
        let blob = dir.join("string.bin");
        StringIndex::build(["a", "b"]).unwrap().save(&blob).unwrap();
        let dest = blob.to_str().unwrap();
        let (code, out, err) = go(&["inspect", dest, "--sections"], "");
        assert_eq!(code, 1);
        // What the header said is still printed before the refusal names the kind.
        assert!(out.contains("kind: StringIndex\n"), "{out}");
        assert!(
            err.contains("--sections is a DictIndex's byte split"),
            "{err}"
        );
        let (code, out, err) = go(&["inspect", dest, "--sections", "--json"], "");
        assert_eq!((code, out.as_str()), (1, ""), "no half-written JSON: {out}");
        assert!(
            err.contains("--sections is a DictIndex's byte split"),
            "{err}"
        );
        let (code, _, err) = go(&["dump", dest, "--sections"], "");
        assert_eq!(code, 2);
        assert!(err.contains("no such option `--sections`"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inspect_on_what_is_not_a_blob_fails_and_names_the_file() {
        let dir = tmpdir();
        let path = dir.join("junk.bin");
        std::fs::write(&path, b"not a blob at all").unwrap();
        let (code, out, err) = go(&["inspect", path.to_str().unwrap()], "");
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("junk.bin: format error"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_build_the_library_refuses_is_reported_rather_than_panicking() {
        let dir = tmpdir();
        let keys = keys_file(&dir, "a\nb\n");
        let dest = dir.join("nosuchdir").join("out.bin");
        let (code, out, err) = go(
            &["build", &keys, dest.to_str().unwrap(), "--index=string"],
            "",
        );
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("io error"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A writer whose every write fails, for the paths that only a broken pipe reaches.
    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_write_that_fails_is_an_error_and_not_a_panic() {
        let mut err = Vec::new();
        let code = run(
            &["--version".to_string()],
            &mut &b""[..],
            &mut Broken,
            &mut err,
        );
        assert_eq!(code, 1);
        assert!(String::from_utf8(err).unwrap().contains("gone"));
    }
}
