// SPDX-License-Identifier: LGPL-3.0-or-later
//! What the occlusion queries of one render pass add up to: one record per query, summed by one GPU thread each
//! (clear.rs `query_sum`).
//!
//! Metal counts passed samples per segment. Every Begin/EndQuery ends the segment, and the next one takes the next
//! 8-byte counter of the visibility region (queue.rs `occlusion_in_pass`). A query's result is the sum of the segments
//! between its Begin and its End, so the address of the first one and a count describe it, also when queries overlap.
//! A record writes only its own query and reads only counters, so all records of a pass can run at once.
use std::collections::HashMap;

/// The query began before this pass: its value so far is added.
pub const KEEP: u32 = 1;
/// Binary occlusion: the result is 0 or 1.
pub const BOOL: u32 = 2;

/// As `query_sum` reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rec {
    /// GPU address of the query's 8 bytes in its heap.
    pub dst: u64,
    /// GPU address of its first counter, and the number of counters from there on.
    pub seg: u64,
    pub n: u32,
    pub flags: u32,
}

#[derive(Default)]
pub struct Recs {
    v: Vec<Rec>,
    /// Highest query address so far. One above it has no record yet: games mostly walk a query heap upwards.
    top: u64,
    /// Record index by query address, filled from the first query on that `top` can't answer for.
    by_dst: HashMap<u64, u32>,
}

impl Recs {
    pub fn as_slice(&self) -> &[Rec] {
        &self.v
    }

    pub fn len(&self) -> u32 {
        self.v.len() as u32
    }

    /// BeginQuery: counts from zero, whatever the query had before.
    pub fn begin(&mut self, q: u64) {
        let r = self.rec(q);
        r.n = 0;
        r.flags = 0;
    }

    /// The segment counted at `seg` ended while `q` was active.
    pub fn add(&mut self, q: u64, seg: u64) {
        let r = self.rec(q);
        if r.n == 0 {
            r.seg = seg;
        }
        // Every counter between two segments of an active query is one of its own too.
        r.n = ((seg - r.seg) / 8) as u32 + 1;
    }

    /// EndQuery of a binary query, after its last `add`.
    pub fn boolean(&mut self, q: u64) {
        self.rec(q).flags |= BOOL;
    }

    fn rec(&mut self, q: u64) -> &mut Rec {
        let i = match self.find(q) {
            Some(i) => i,
            None => {
                let i = self.v.len();
                self.v.push(Rec { dst: q, seg: 0, n: 0, flags: KEEP });
                self.top = self.top.max(q);
                if !self.by_dst.is_empty() {
                    self.by_dst.insert(q, i as u32);
                }
                i
            }
        };
        &mut self.v[i]
    }

    fn find(&mut self, q: u64) -> Option<usize> {
        if q > self.top {
            return None;
        }
        // End right after Begin.
        if self.v.last().is_some_and(|r| r.dst == q) {
            return Some(self.v.len() - 1);
        }
        if self.by_dst.is_empty() {
            self.by_dst.extend(self.v.iter().enumerate().map(|(i, r)| (r.dst, i as u32)));
        }
        self.by_dst.get(&q).map(|&i| i as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAP: u64 = 0x10_0000;
    const REGION: u64 = 0x80_0000;

    fn slot(q: usize) -> u64 {
        HEAP + 8 * q as u64
    }

    /// `query_sum`, records in the order given.
    fn run(recs: &[Rec], order: &[usize], counters: &[u64], heap: &mut [u64]) {
        for &i in order {
            let r = recs[i];
            let d = ((r.dst - HEAP) / 8) as usize;
            let mut s = if r.flags & KEEP != 0 { heap[d] } else { 0 };
            for k in 0..r.n as usize {
                s += counters[((r.seg - REGION) / 8) as usize + k];
            }
            heap[d] = if r.flags & BOOL != 0 { (s != 0) as u64 } else { s };
        }
    }

    #[test]
    fn simple_nested_repeated_and_binary() {
        let mut r = Recs::default();
        // Query 3 is active when the pass starts, with counter 0 running.
        r.add(slot(3), REGION);
        r.begin(slot(1)); // counter 1: 3 and 1
        r.add(slot(3), REGION + 8);
        r.add(slot(1), REGION + 8); // End(1), counter 2: only 3
        r.add(slot(3), REGION + 16);
        r.begin(slot(1)); // begun again, counter 3: 3 and 1
        r.add(slot(3), REGION + 24);
        r.boolean(slot(3)); // binary End(3), counter 4: only 1
        r.add(slot(1), REGION + 24);
        r.add(slot(1), REGION + 32);
        let want = [Rec { dst: slot(3), seg: REGION, n: 4, flags: KEEP | BOOL }, Rec { dst: slot(1), seg: REGION + 24, n: 2, flags: 0 }];
        assert_eq!(r.as_slice(), want);
        let mut heap = [9, 9, 9, 5];
        run(r.as_slice(), &[1, 0], &[1, 2, 3, 4, 5], &mut heap);
        assert_eq!(heap, [9, 9, 9, 1]);
    }

    /// Random passes against the steps in recording order (`query_ops`), with the records run in a random order.
    #[test]
    fn same_as_the_steps_in_order() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 20) as usize % n
        };
        for round in 0..3000 {
            let queries = [4, 40][round % 2];
            let mut want: Vec<u64> = (0..queries).map(|_| rnd(3) as u64).collect();
            let mut heap = want.clone();
            let mut active: Vec<usize> = Vec::new();
            for _pass in 0..3 {
                let (mut recs, mut steps) = (Recs::default(), Vec::new());
                let mut counters: Vec<u64> = Vec::new();
                let mut open = (!active.is_empty()).then(|| {
                    counters.push(rnd(3) as u64);
                    0usize
                });
                for _ in 0..rnd(60) {
                    if let Some(c) = open.take() {
                        for &a in &active {
                            recs.add(slot(a), REGION + 8 * c as u64);
                            steps.push((1, a, c));
                        }
                    }
                    // Half of the rounds walk the heap upwards, as most games do.
                    let q = if round % 4 < 2 { counters.len() % queries } else { rnd(queries) };
                    if active.contains(&q) && rnd(5) != 0 {
                        active.retain(|&a| a != q);
                        if rnd(3) == 0 {
                            recs.boolean(slot(q));
                            steps.push((2, q, 0));
                        }
                    } else {
                        recs.begin(slot(q));
                        steps.push((0, q, 0));
                        if !active.contains(&q) {
                            active.push(q);
                        }
                    }
                    if !active.is_empty() {
                        counters.push(rnd(3) as u64);
                        open = Some(counters.len() - 1);
                    }
                }
                for (kind, q, c) in steps {
                    match kind {
                        0 => want[q] = 0,
                        1 => want[q] += counters[c],
                        _ => want[q] = (want[q] != 0) as u64,
                    }
                }
                let mut order: Vec<usize> = (0..recs.as_slice().len()).collect();
                for i in (1..order.len()).rev() {
                    order.swap(i, rnd(i + 1));
                }
                run(recs.as_slice(), &order, &counters, &mut heap);
                let mut dst: Vec<u64> = recs.as_slice().iter().map(|r| r.dst).collect();
                dst.sort_unstable();
                dst.dedup();
                assert_eq!(dst.len(), recs.as_slice().len(), "two records write one query (round {round})");
                assert_eq!(heap, want, "round {round}");
                // A segment still open at the end of the pass is counted on in the next one: none is lost here because
                // its counter only joins the sum when it ends.
                if let Some(c) = open {
                    for &a in &active {
                        want[a] += counters[c];
                        heap[a] += counters[c];
                    }
                }
            }
        }
    }
}
