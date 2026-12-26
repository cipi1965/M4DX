// SPDX-License-Identifier: LGPL-3.0-or-later
//! Which chunks of a call the helper thread gets (queue.rs `submit_chunks`). No Metal in here.
//!
//! The helper encodes a chunk from a guessed start state: the one the chunk at that cut had the last time. A wrong guess
//! is thrown away and the queue thread encodes the chunk again. Some cuts are nearly always guessed wrong, others nearly
//! always right, so with `M4DX_TUNE=1` each cut keeps its last 8 outcomes and only the cuts that do well are sent. The
//! guess is compared with the real start state whether the chunk was sent or not, so a cut that got better is found
//! without trials. A chunk that isn't sent is encoded by the queue thread at its place: same cuts, same commits, same
//! commands. Unset or anything else: every chunk is sent.
use std::collections::HashMap;
use std::sync::OnceLock;

/// `M4DX_TUNE=1`, read once.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_TUNE").is_ok_and(|v| v.trim() == "1"))
}

/// Start sending at this many right guesses of the last 8,
const START: u32 = 6;
/// go on while there are at least this many. The gap keeps a repeating pattern from switching it all the time.
const STAY: u32 = 4;

/// A cut's last 8 outcomes (1 = the guess was right, newest in bit 0), and whether its chunks are being sent.
#[derive(Clone, Copy, Default, Debug)]
struct Trust {
    last: u8,
    sending: bool,
}

impl Trust {
    fn send(&mut self) -> bool {
        self.sending = self.last.count_ones() >= if self.sending { STAY } else { START };
        self.sending
    }

    fn saw(&mut self, right: bool) {
        self.last = self.last << 1 | right as u8;
    }
}

/// A cut of a call: (lists in the call, first list of the chunk).
pub type Cut = (usize, usize);

/// The start state each cut's chunk had the last time, and how far that is to be trusted.
pub struct Cuts<S> {
    on: bool,
    cuts: HashMap<Cut, (S, Trust)>,
}

impl<S: Clone + PartialEq> Cuts<S> {
    pub fn new(on: bool) -> Cuts<S> {
        Cuts { on, cuts: HashMap::new() }
    }

    /// The start state to guess for the next chunk of `cut` if the helper gets it, None if it doesn't. `fresh`: the guess
    /// for a cut not seen before, which is sent only with the rule off.
    pub fn guess(&mut self, cut: Cut, fresh: impl FnOnce() -> S) -> Option<S> {
        match self.cuts.get_mut(&cut) {
            Some((s, t)) => (!self.on || t.send()).then(|| s.clone()),
            None => (!self.on).then(fresh),
        }
    }

    /// The rule is on, and `state` is what `guess` had for this cut (asked before `learn`).
    pub fn expected(&self, cut: Cut, state: &S) -> bool {
        self.on && self.cuts.get(&cut).is_some_and(|(s, _)| s == state)
    }

    /// The chunk's real start state. `right`: a helper's work from the guess can be used. `lost`: the guess was right and
    /// the helper's work was lost all the same (a wait in mid-chunk, timestamps). Comparing states can't show that before
    /// it happens, so the cut starts again: one that always fails is sent 1 time in 7.
    pub fn learn(&mut self, cut: Cut, state: S, right: bool, lost: bool) {
        let t = self.cuts.get(&cut).map_or(Trust::default(), |c| c.1);
        let mut t = if lost { Trust::default() } else { t };
        if !lost {
            t.saw(right);
        }
        self.cuts.insert(cut, (state, t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From any state 6 right guesses in a row are enough to be sent and 5 wrong ones to be stopped: nothing in a cut's
    /// past keeps a good one from the helper or a bad one on it.
    #[test]
    fn no_state_is_stuck() {
        for (last, sending) in (0..=255).flat_map(|l| [(l, false), (l, true)]) {
            let (mut good, mut bad) = (Trust { last, sending }, Trust { last, sending });
            (0..6).for_each(|_| good.saw(true));
            assert!(good.send(), "{last:08b} {sending}");
            bad.send();
            (0..5).for_each(|_| bad.saw(false));
            assert!(!bad.send(), "{last:08b} {sending}");
        }
    }

    /// Every repeating pattern of up to 12 outcomes, against the better of "always send" and "never send" for it (a right
    /// chunk sent = +1, a wrong one = -1).
    #[test]
    fn repeating_patterns() {
        let mut worst = (0.0, 0, 0u32);
        for len in 1..=12usize {
            for p in 0..1u32 << len {
                let (mut t, mut gain, mut sum) = (Trust::default(), 0i32, 0i32);
                for i in 0..40 * len {
                    let right = p >> (i % len) & 1 == 1;
                    let sent = t.send();
                    if i >= 16 * len {
                        let v = if right { 1 } else { -1 };
                        (gain, sum) = (gain + sent as i32 * v, sum + v);
                    }
                    t.saw(right);
                }
                let loss = (sum.max(0) - gain) as f64 / (24 * len) as f64;
                if loss > worst.0 {
                    worst = (loss, len, p);
                }
            }
        }
        println!("most lost per chunk: {:.2} (length {}, {:b})", worst.0, worst.1, worst.2);
        // 6 right, 5 wrong: the rule starts after the last right one and stops after the last wrong one.
        assert!(worst.0 <= 0.55, "{worst:?}");
    }

    /// Plays one call: per cut (first list, real start state) whether it was sent and whether that was of use.
    fn call(c: &mut Cuts<u32>, lists: usize, chunks: &[(usize, u32)], n: &mut [u32; 3]) {
        let sent: Vec<Option<u32>> = chunks.iter().map(|&(first, _)| c.guess((lists, first), || 0)).collect();
        for (&(first, state), sent) in chunks.iter().zip(sent) {
            let right = c.expected((lists, first), &state);
            assert!(sent.is_none_or(|g| (g == state) == right));
            match (sent.is_some(), right) {
                (true, true) => n[0] += 1,
                (true, false) => n[1] += 1,
                (false, true) => n[2] += 1,
                _ => {}
            }
            c.learn((lists, first), state, right, false);
        }
    }

    /// Menu, level load, play, another level, menu again. A cut that is good in the phase has its helper back after 7 frames at
    /// most, whatever came before, and a phase change costs 5 wasted chunks per cut at most.
    #[test]
    fn a_game_that_changes() {
        let mut c = Cuts::new(true);
        let frames = 200;
        // [sent and used, sent and wasted, right but kept] of a phase; `f`: the frame's two cuts of a 9-list call.
        let mut phase = |f: &dyn Fn(u32) -> [(usize, u32); 2]| {
            let mut n = [0; 3];
            (0..frames).for_each(|i| call(&mut c, 9, &f(i), &mut n));
            n
        };
        // Menu: both cuts steady.
        let menu = phase(&|_| [(3, 10), (6, 20)]);
        assert_eq!(menu, [2 * (frames - 7), 0, 12]);
        // Load: every frame another state.
        assert_eq!(phase(&|i| [(3, 1000 + i), (6, 5000 + i)]), [0, 10, 0]);
        // Play: the first cut steady in a new state, the second never.
        let play = phase(&|i| [(3, 11), (6, 9000 + i)]);
        assert_eq!(play, [frames - 7, 0, 6]);
        // The next level swaps them.
        assert_eq!(phase(&|i| [(3, 20_000 + i), (6, 21)]), [frames - 7, 5, 6]);
        // Back in the menu. The second cut only changes state: one wrong guess, and it stays with the helper.
        assert_eq!(phase(&|_| [(3, 10), (6, 20)]), [frames - 7 + frames - 1, 1, 6]);
        // Calls with other numbers of lists have records of their own.
        let mut n = [0; 3];
        (0..10).for_each(|_| call(&mut c, 12, &[(3, 1)], &mut n));
        assert_eq!(n, [3, 0, 6]);
    }

    /// The state is right but the helper can't do the chunk: 1 of 7 is tried.
    #[test]
    fn helper_failures() {
        let mut c = Cuts::new(true);
        c.learn((9, 4), 1, false, false);
        let sent = (0..700).filter(|_| {
            let sent = c.guess((9, 4), || 0).is_some();
            c.learn((9, 4), 1, true, sent);
            sent
        });
        assert_eq!(sent.count(), 100);
    }

    #[test]
    fn off_sends_everything() {
        let mut c = Cuts::new(false);
        assert_eq!(c.guess((9, 4), || 7), Some(7));
        for i in 0..20 {
            c.learn((9, 4), i, false, false);
            assert_eq!(c.guess((9, 4), || 7), Some(i));
            assert!(!c.expected((9, 4), &i));
        }
    }
}
