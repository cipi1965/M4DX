// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_PSO_PRIO`: the CPU priority of a thread while it creates a pipeline.
//!
//! Games compile shaders on threads of the lowest Windows priority (HZD: nine `AsyncPsoQueue` threads). Wine gives
//! those Mach importance -31, base priority 0: macOS runs them on the efficiency cores only (up to importance -27),
//! after every other process, background ones included. Such a thread does about a fifth of the work of a normal one
//! on an idle M2 Pro and far less on a busy one, and conversion runs on the calling thread. The guard raises a thread
//! below the target to it for the length of the call. The default target stays well below a normal thread's 0, so
//! the game's own threads still go first.
//!
//! `M4DX_PSO_PRIO=0` (default): off. `1`: importance -20. A negative number: that importance.
use std::sync::OnceLock;

const THREAD_PRECEDENCE_POLICY: u32 = 3;
const THREAD_LATENCY_QOS_POLICY: u32 = 7;
const THREAD_THROUGHPUT_QOS_POLICY: u32 = 8;
/// `LATENCY_QOS_TIER_1`, `THROUGHPUT_QOS_TIER_1`: what Wine gives a thread of normal priority.
const LATENCY_TIER_1: i32 = (0xff << 16) | 2;
const THROUGHPUT_TIER_1: i32 = (0xfe << 16) | 2;
const DEFAULT_TARGET: i32 = -20;

unsafe extern "C" {
    fn pthread_self() -> *mut std::ffi::c_void;
    /// Doesn't add a reference to the port.
    fn pthread_mach_thread_np(t: *mut std::ffi::c_void) -> u32;
    fn thread_policy_set(thread: u32, flavor: u32, info: *const i32, count: u32) -> i32;
    fn thread_policy_get(thread: u32, flavor: u32, info: *mut i32, count: *mut u32, get_default: *mut i32) -> i32;
}

/// One of the three one-word policies used here, for the calling thread.
fn get(flavor: u32) -> Option<i32> {
    let (mut v, mut n, mut default) = (0i32, 1u32, 0i32);
    let kr = unsafe { thread_policy_get(pthread_mach_thread_np(pthread_self()), flavor, &mut v, &mut n, &mut default) };
    (kr == 0 && n == 1 && default == 0).then_some(v)
}

fn set(flavor: u32, v: i32) -> bool {
    unsafe { thread_policy_set(pthread_mach_thread_np(pthread_self()), flavor, &v, 1) == 0 }
}

fn parse(v: Option<&str>) -> Option<i32> {
    match v?.trim().parse::<i32>().ok()? {
        0 => None,
        n if n < 0 => Some(n.max(-31)),
        _ => Some(DEFAULT_TARGET),
    }
}

fn target() -> Option<i32> {
    static T: OnceLock<Option<i32>> = OnceLock::new();
    *T.get_or_init(|| parse(std::env::var("M4DX_PSO_PRIO").ok().as_deref()))
}

/// Restores the thread's own policies when dropped.
pub struct Raised {
    target: i32,
    old: [(u32, Option<i32>); 3],
}

/// Raises the calling thread for a pipeline creation; `None` if the switch is off or the thread isn't below the target.
pub fn raise() -> Option<Raised> {
    raise_to(target()?)
}

fn raise_to(target: i32) -> Option<Raised> {
    let importance = get(THREAD_PRECEDENCE_POLICY)?;
    if importance >= target {
        return None;
    }
    let old = [
        (THREAD_LATENCY_QOS_POLICY, get(THREAD_LATENCY_QOS_POLICY)),
        (THREAD_THROUGHPUT_QOS_POLICY, get(THREAD_THROUGHPUT_QOS_POLICY)),
        (THREAD_PRECEDENCE_POLICY, Some(importance)),
    ];
    if !set(THREAD_PRECEDENCE_POLICY, target) {
        return None;
    }
    // Only tiers that can be put back.
    if old[0].1.is_some() {
        set(THREAD_LATENCY_QOS_POLICY, LATENCY_TIER_1);
    }
    if old[1].1.is_some() {
        set(THREAD_THROUGHPUT_QOS_POLICY, THROUGHPUT_TIER_1);
    }
    crate::stats::count(crate::stats::PSO_PRIO, 1);
    Some(Raised { target, old })
}

impl Drop for Raised {
    fn drop(&mut self) {
        // The app changed the priority meanwhile (SetThreadPriority goes through wineserver): that value stays.
        if get(THREAD_PRECEDENCE_POLICY) != Some(self.target) {
            return;
        }
        for (flavor, v) in self.old {
            if let Some(v) = v {
                set(flavor, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch() {
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("x")), None);
        assert_eq!(parse(Some("1")), Some(DEFAULT_TARGET));
        assert_eq!(parse(Some("-11")), Some(-11));
        assert_eq!(parse(Some("-99")), Some(-31));
    }

    #[test]
    fn raises_and_restores() {
        std::thread::spawn(|| {
            // As Wine's apply_thread_priority sets THREAD_PRIORITY_LOWEST.
            assert!(set(THREAD_PRECEDENCE_POLICY, -31));
            set(THREAD_LATENCY_QOS_POLICY, (0xff << 16) | 4);
            set(THREAD_THROUGHPUT_QOS_POLICY, (0xfe << 16) | 6);
            let before = [THREAD_PRECEDENCE_POLICY, THREAD_LATENCY_QOS_POLICY, THREAD_THROUGHPUT_QOS_POLICY].map(get);
            {
                let g = raise_to(-20);
                assert!(g.is_some());
                assert_eq!(get(THREAD_PRECEDENCE_POLICY), Some(-20));
                assert!(raise_to(-20).is_none(), "nested calls do nothing");
            }
            assert_eq!([THREAD_PRECEDENCE_POLICY, THREAD_LATENCY_QOS_POLICY, THREAD_THROUGHPUT_QOS_POLICY].map(get), before);
            {
                let _g = raise_to(-20);
                assert!(set(THREAD_PRECEDENCE_POLICY, -5));
            }
            assert_eq!(get(THREAD_PRECEDENCE_POLICY), Some(-5), "a change from outside stays");
        })
        .join()
        .unwrap();
    }
}
