// SPDX-License-Identifier: LGPL-3.0-or-later
//! Counts the MTLSharedEvents M4DX has made and that are still alive, whoever keeps them (fences, queue timelines, events a rewind
//! replaced and a queue still holds): an object attached to each event goes when Metal frees the event.
//!
//! Why: once about 1,990 MTLSharedEvents are alive on the whole Mac, other programs' included, Metal ignores queue waits on events
//! made after that, without an error, and work runs before what it waits for (plain Metal program, M5 Max, macOS 27.2.1,
//! 28 Dec 2026: 1,991 others hold, 1,992 mostly not). Events made before keep working; non-shared MTLEvents don't count.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use objc2::rc::Retained;
use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread};
use objc2_metal::{MTLDevice, MTLSharedEvent};

/// Well below the limit, as other programs have events too.
const WARN: u64 = 1000;

pub(crate) struct Count {
    live: AtomicU64,
    peak: AtomicU64,
}

pub(crate) static EVENTS: Count = Count::new();

impl Count {
    const fn new() -> Count {
        Count { live: AtomicU64::new(0), peak: AtomicU64::new(0) }
    }

    /// Whether this is the first time WARN are alive.
    fn add(&self) -> bool {
        let n = self.live.fetch_add(1, Relaxed) + 1;
        self.peak.fetch_max(n, Relaxed) < WARN && n >= WARN
    }

    /// (alive now, the most there ever were).
    pub(crate) fn get(&self) -> (u64, u64) {
        (self.live.load(Relaxed), self.peak.load(Relaxed))
    }
}

struct Alive(&'static Count);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Relaxed);
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the ivar is Send and Sync.
    #[unsafe(super(NSObject))]
    #[ivars = Alive]
    struct Token;
);

impl Token {
    fn new(c: &'static Count) -> Retained<Token> {
        let t = Token::alloc().set_ivars(Alive(c));
        unsafe { msg_send![super(t), init] }
    }
}

/// `newSharedEvent`, counted.
pub(crate) fn shared_event(device: &ProtocolObject<dyn MTLDevice>) -> Option<Retained<ProtocolObject<dyn MTLSharedEvent>>> {
    counted(device, &EVENTS)
}

fn counted(device: &ProtocolObject<dyn MTLDevice>, c: &'static Count) -> Option<Retained<ProtocolObject<dyn MTLSharedEvent>>> {
    static KEY: u8 = 0;
    let ev = device.newSharedEvent()?;
    if c.add() {
        eprintln!("m4dx: {WARN} shared events alive: from about 2000 on the whole Mac, Metal ignores queue waits on new ones");
    }
    let t = Token::new(c);
    // SAFETY: both are live objects; the event keeps the token until it is freed.
    unsafe {
        objc2::ffi::objc_setAssociatedObject(
            Retained::as_ptr(&ev) as *mut _,
            &KEY as *const u8 as *const _,
            Retained::as_ptr(&t) as *mut _,
            objc2::ffi::OBJC_ASSOCIATION_RETAIN,
        )
    };
    Some(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_until_the_last_reference_goes() {
        static C: Count = Count::new();
        let d = objc2_metal::MTLCreateSystemDefaultDevice().unwrap();
        objc2::rc::autoreleasepool(|_| {
            let (a, b) = (counted(&d, &C).unwrap(), counted(&d, &C).unwrap());
            let again = a.clone();
            drop(a);
            assert_eq!(C.get(), (2, 2), "still referenced");
            drop(again);
            assert_eq!(C.get(), (1, 2));
            drop(b);
        });
        assert_eq!(C.get(), (0, 2));
    }

    #[test]
    fn warns_once() {
        static C: Count = Count::new();
        assert_eq!((0..WARN + 50).filter(|_| C.add()).count(), 1);
        C.live.store(0, Relaxed);
        assert_eq!((0..WARN + 50).filter(|_| C.add()).count(), 0, "not again after going down");
    }
}
