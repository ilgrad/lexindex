//! A deterministic replay of the frontier's cold pass — every key once, in `frontier_lex`'s shuffle
//! — through a simulated Zen 3 hierarchy with `local/2026-10-25-research/tries/dasim_lib.jl`'s
//! parameters and policy: L1d 32 KiB 8-way, L2 512 KiB 8-way, L3 16 MiB 16-way, 64 B lines, LRU,
//! each level probed in turn and filled on a miss; TLB 64 entries, then 2048 16-way; the index on
//! 2 MiB pages, the queries on 4 KiB. The regions sit at `dasim_lib.jl`'s virtual addresses, so a
//! cell here and one of `local/da3sim` differ only by the shuffle and the query layout.
//!
//! Nothing here is timed: every number is a count of the loads [`Bda2::walk`](crate::Bda2::walk)
//! reports, by the level that would serve them.

use crate::{Bda2, Trace};

const LINE: u32 = 6;
const A_TAB: u64 = 0x0100_0000;
const A_SLOT: u64 = 0x1000_0000;
const A_TAIL: u64 = 0x8000_0000;
const A_QRY: u64 = 0x4_0000_0000;
const A_QARR: u64 = 0x6_0000_0000;
const A_INLINE: u64 = 0x7_0000_0000;
const A_HEAP: u64 = 0x8_0000_0000;
/// libstdc++'s and `frontier_lex`'s inline-query limit.
const SSO: usize = 15;

struct Level {
    mask: usize,
    ways: usize,
    tags: Vec<u64>,
    stamp: Vec<u64>,
}

impl Level {
    fn new(bytes: usize, ways: usize) -> Self {
        let sets = (bytes >> LINE) / ways;
        Self {
            mask: sets - 1,
            ways,
            tags: vec![u64::MAX; sets * ways],
            stamp: vec![0; sets * ways],
        }
    }

    /// Whether `tag` is present; it is the most recent either way.
    #[inline]
    fn probe(&mut self, tag: u64, clock: u64) -> bool {
        let s = (tag as usize & self.mask) * self.ways;
        let set = s..s + self.ways;
        if let Some(w) = self.tags[set.clone()].iter().position(|&t| t == tag) {
            self.stamp[s + w] = clock;
            return true;
        }
        let victim = s
            + (0..self.ways)
                .min_by_key(|&w| self.stamp[s + w])
                .expect("a set has ways");
        self.tags[victim] = tag;
        self.stamp[victim] = clock;
        false
    }
}

pub struct Hier {
    l1: Level,
    l2: Level,
    l3: Level,
    tlb1: Level,
    tlb2: Level,
    clock: u64,
    walks: u64,
}

impl Hier {
    pub fn new(l3_bytes: usize) -> Self {
        Self {
            l1: Level::new(32 << 10, 8),
            l2: Level::new(512 << 10, 8),
            l3: Level::new(l3_bytes, 16),
            tlb1: Level::new(64 << LINE, 64),
            tlb2: Level::new(2048 << LINE, 16),
            clock: 0,
            walks: 0,
        }
    }

    /// The level that serves `addr`: 1 L1, 2 L2, 3 L3, 4 DRAM.
    fn access(&mut self, addr: u64, huge: bool) -> usize {
        self.clock += 1;
        let page = if huge {
            (addr >> 21) | 1 << 62
        } else {
            addr >> 12
        };
        if !self.tlb1.probe(page, self.clock) && !self.tlb2.probe(page, self.clock) {
            self.walks += 1;
        }
        let line = addr >> LINE;
        if self.l1.probe(line, self.clock) {
            1
        } else if self.l2.probe(line, self.clock) {
            2
        } else if self.l3.probe(line, self.clock) {
            3
        } else {
            4
        }
    }

    /// Every line of `[addr, addr + len)`: the slowest level among them, and how many lines.
    fn access_range(&mut self, addr: u64, len: usize, huge: bool) -> (usize, usize) {
        let first = addr >> LINE;
        let last = (addr + len as u64 - 1) >> LINE;
        let mut worst = 0;
        for line in first..=last {
            worst = worst.max(self.access(line << LINE, huge));
        }
        (worst, (last - first + 1) as usize)
    }
}

/// How the probes lie in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queries {
    /// `dasim_lib.jl`'s: the keys' bytes back to back in probe order.
    Stream,
    /// `frontier_lex`'s: a `&str` array, keys of up to 15 bytes copied into a 15-byte slot each in
    /// probe order, longer ones in heap copies allocated in key order (glibc chunks).
    Real,
}

enum Event {
    Table(u32),
    Slot(usize),
    Tail(usize, usize),
}

#[derive(Default)]
struct Recorder {
    events: Vec<Event>,
}

impl Trace for Recorder {
    fn table(&mut self, cp: u32) {
        self.events.push(Event::Table(cp));
    }
    fn slot(&mut self, s: usize) {
        self.events.push(Event::Slot(s));
    }
    fn tail(&mut self, off: usize, len: usize) {
        self.events.push(Event::Tail(off, len));
    }
}

/// Per-lookup means of the cold pass.
#[derive(Clone, Debug, Default)]
pub struct Counts {
    pub probes: u64,
    /// Slot loads: one a character of the walk.
    pub steps: f64,
    /// Lookups that read the tail (a fraction).
    pub tail_reads: f64,
    pub tail_bytes: f64,
    pub tail_lines: f64,
    /// Loads on the chain: slots, then the tail.
    pub dependent: f64,
    /// Distinct 64-byte lines of the chain (slots and tail) a lookup touches.
    pub chain_lines: f64,
    /// The chain's loads by the level that serves them, L1 / L2 / L3 / DRAM; the tail counted at
    /// its slowest line.
    pub dep_level: [f64; 4],
    pub tail_level: [f64; 4],
    /// Code-table loads past L1 (beside the chain: their address comes from the key).
    pub table_l2_plus: f64,
    pub query_dram: f64,
    pub tlb_walks: f64,
    /// Chain lines first touched by this lookup: the DRAM fills an unbounded cache would still take.
    pub compulsory: f64,
    /// Distinct chain lines the whole pass touches, and those touched by eight lookups or more, MiB.
    pub footprint_mib: f64,
    pub hot_mib: f64,
    /// Slot loads that straddle two lines (7-byte slots only).
    pub straddles: f64,
}

/// `frontier_lex`'s shuffle: xorshift64 seeded `seed | 1`, Fisher-Yates from the top.
pub fn shuffled(n: usize, seed: u64) -> Vec<u32> {
    let mut order: Vec<u32> = (0..n as u32).collect();
    let mut s = seed | 1;
    for i in (1..n).rev() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let j = (s % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }
    order
}

/// Replays the cold pass over `keys` (sorted, the index's own) in `order`.
pub fn cold_pass<const S: usize, const F: u8, K: AsRef<str>>(
    d: &Bda2<S, F>,
    keys: &[K],
    order: &[u32],
    queries: Queries,
    l3_bytes: usize,
) -> Counts {
    let n = order.len();
    let mut h = Hier::new(l3_bytes);
    let mut c = Counts {
        probes: n as u64,
        ..Counts::default()
    };
    // Where each probe's bytes live.
    let mut qaddr = vec![0u64; n];
    match queries {
        Queries::Stream => {
            let mut a = A_QRY;
            for (j, &i) in order.iter().enumerate() {
                qaddr[j] = a;
                a += keys[i as usize].as_ref().len() as u64;
            }
        }
        Queries::Real => {
            let mut heap = vec![0u64; keys.len()];
            let mut a = A_HEAP;
            for (i, k) in keys.iter().enumerate() {
                let len = k.as_ref().len();
                if len > SSO {
                    heap[i] = a + 16;
                    a += (len as u64 + 8 + 15).max(32) & !15;
                }
            }
            for (j, &i) in order.iter().enumerate() {
                let len = keys[i as usize].as_ref().len();
                qaddr[j] = if len > SSO {
                    heap[i as usize]
                } else {
                    A_INLINE + (SSO * j) as u64
                };
            }
        }
    }
    let slot_lines = (S * d.stats.slots).div_ceil(64) + 1;
    let tail_lines = d.stats.tail_bytes.div_ceil(64) + 1;
    // Lookups that touched each line, saturating at 255.
    let mut touched_slot = vec![0u8; slot_lines];
    let mut touched_tail = vec![0u8; tail_lines];
    let mut rec = Recorder::default();
    let mut lines: Vec<u64> = Vec::new();
    let (mut dep, mut tail_lv) = ([0u64; 5], [0u64; 5]);
    let (mut steps, mut tails, mut tail_bytes, mut tail_ln, mut chain_ln) = (0u64, 0, 0, 0, 0);
    let (mut table_far, mut query_dram, mut compulsory, mut straddles) = (0u64, 0u64, 0u64, 0u64);
    for (j, &i) in order.iter().enumerate() {
        let key = keys[i as usize].as_ref();
        if queries == Queries::Real {
            h.access_range(A_QARR + 16 * j as u64, 16, false);
        }
        let (lv, _) = h.access_range(qaddr[j], key.len().max(1), false);
        query_dram += u64::from(lv == 4);
        rec.events.clear();
        let got = d.walk(key, &mut rec);
        assert_eq!(got, Some(i), "member {key:?} answered {got:?}");
        lines.clear();
        for e in &rec.events {
            match *e {
                Event::Table(cp) => {
                    table_far += u64::from(h.access(A_TAB + 2 * u64::from(cp), true) > 1);
                }
                Event::Slot(s) => {
                    let a = A_SLOT + (S * s) as u64;
                    let (lv, nl) = h.access_range(a, if S == 8 { 8 } else { 7 }, true);
                    straddles += u64::from(nl > 1);
                    dep[lv] += 1;
                    steps += 1;
                    for l in (a >> LINE)..=((a + S as u64 - 1) >> LINE) {
                        lines.push(l);
                    }
                }
                Event::Tail(off, len) => {
                    let a = A_TAIL + off as u64;
                    let (lv, nl) = h.access_range(a, len, true);
                    tail_lv[lv] += 1;
                    tails += 1;
                    tail_bytes += len as u64;
                    tail_ln += nl as u64;
                    for l in (a >> LINE)..=((a + len as u64 - 1) >> LINE) {
                        lines.push(l);
                    }
                }
            }
        }
        lines.sort_unstable();
        lines.dedup();
        chain_ln += lines.len() as u64;
        for &l in &lines {
            let t = if l >= A_TAIL >> LINE {
                &mut touched_tail[(l - (A_TAIL >> LINE)) as usize]
            } else {
                &mut touched_slot[(l - (A_SLOT >> LINE)) as usize]
            };
            compulsory += u64::from(*t == 0);
            *t = t.saturating_add(1);
        }
    }
    let f = |x: u64| x as f64 / n as f64;
    let mib = |lines: usize| (lines * 64) as f64 / f64::from(1 << 20);
    let count = |v: &[u8], at_least: u8| v.iter().filter(|&&t| t >= at_least).count();
    c.steps = f(steps);
    c.tail_reads = f(tails);
    c.tail_bytes = f(tail_bytes);
    c.tail_lines = f(tail_ln);
    c.dependent = f(steps + tails);
    c.chain_lines = f(chain_ln);
    for lv in 1..=4 {
        c.dep_level[lv - 1] = f(dep[lv]);
        c.tail_level[lv - 1] = f(tail_lv[lv]);
    }
    c.table_l2_plus = f(table_far);
    c.query_dram = f(query_dram);
    c.tlb_walks = f(h.walks);
    c.compulsory = f(compulsory);
    c.footprint_mib = mib(count(&touched_slot, 1) + count(&touched_tail, 1));
    c.hot_mib = mib(count(&touched_slot, 8) + count(&touched_tail, 8));
    c.straddles = f(straddles);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_the_oldest() {
        // One set of two ways: a, b, a, c evicts b.
        let mut l = Level::new(2 << LINE, 2);
        assert!(!l.probe(1, 1));
        assert!(!l.probe(2, 2));
        assert!(l.probe(1, 3));
        assert!(!l.probe(3, 4));
        assert!(l.probe(1, 5));
        assert!(!l.probe(2, 6));
    }

    #[test]
    fn the_shuffle_is_frontier_lex_s() {
        // A permutation, and the same one every time.
        let a = shuffled(1000, 2);
        let mut b = a.clone();
        b.sort_unstable();
        assert_eq!(b, (0..1000).collect::<Vec<u32>>());
        assert_eq!(a, shuffled(1000, 2));
    }
}
