// SPDX-License-Identifier: LGPL-3.0-or-later
//! Pipeline-creation caches (`M4DX_PSO_CACHE`, on by default, `=0` turns it off; `M4DX_PSO_ARCHIVE`, off by
//! default).
//!
//! Measured on HZD's 25,330 pipelines (m4dx-replay --pso-bench, M5 Max): with every cache warm, ~65 % of
//! PSO creation time is the DXIL rewrites, which run before the MSC cache lookup; 23-40 % of the D3D12
//! PSOs differ only in state Metal sets per draw and map to a Metal pipeline that already exists; and a
//! Metal compiler-cache miss costs ~20 ms per pipeline on one thread. `M4DX_PSO_CACHE` (unless `0`):
//!
//! - shader_cache keys conversions on the application's bytecode (`shader_cache::key_pre`), so a hit
//!   skips DXBC conversion and the rewrites as well as MSC;
//! - D3D12 PSOs whose Metal descriptor would be equal share one Metal pipeline state (weakly held; one
//!   creator per key at a time, so concurrent duplicates wait for the first).
//!
//! `M4DX_PSO_ARCHIVE=1` (or a directory; default `~/Library/Caches/M4DX/pso`) adds one `MTLBinaryArchive`
//! file per Metal pipeline holding its GPU binaries, for when Metal's own compiler cache (shared by
//! everything under the Wine loader) no longer holds them. A later run opens it and creates the pipeline
//! with `FailOnBinaryArchiveMiss`; a miss (other OS/GPU, damaged file) compiles as before and rewrites the
//! file. Metal checks archive entries against the descriptor, so a stale or colliding file can only miss.
//! Costs: writing an archive is ~17 ms per pipeline (background threads), ~70 KB per pipeline on disk,
//! and a hit (~0.5 ms with the open) is slower than a Metal compiler-cache hit (~0.1 ms).
//!
//! Pipeline key: FNV-1a 128 over a format tag, the Metal device name, the OS version and everything the
//! Metal descriptor is built from (pipeline.rs).
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::Message;
use objc2::rc::{Retained, Weak};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSCopying, NSError, NSProcessInfo, NSString, NSURL};
use objc2_metal::*;

use crate::shader_cache::Fnv128;

const FORMAT: &[u8] = b"m4dx-pso-cache-1";

enum Mode {
    Off,
    Memory,
    Archive(PathBuf),
}

fn mode() -> &'static Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    M.get_or_init(|| {
        // M4DX_PSO_CACHE is on unless set to 0 (default since 2026-12-05); 0 also turns the archive off.
        if std::env::var("M4DX_PSO_CACHE").is_ok_and(|v| v == "0") {
            return Mode::Off;
        }
        let on = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && v != "0");
        if let Some(v) = on("M4DX_PSO_ARCHIVE") {
            let d = if v == "1" {
                match std::env::var("HOME") {
                    Ok(h) => PathBuf::from(h).join("Library/Caches/M4DX/pso"),
                    Err(_) => return Mode::Memory,
                }
            } else {
                PathBuf::from(v)
            };
            return if std::fs::create_dir_all(&d).is_ok() {
                Mode::Archive(d)
            } else {
                Mode::Memory
            };
        }
        Mode::Memory
    })
}

/// The PSO caches are on (M4DX_PSO_CACHE isn't 0).
pub fn enabled() -> bool {
    !matches!(mode(), Mode::Off)
}

/// Starts a key: format, device and OS, so binaries of another GPU or OS are never looked up.
pub fn key_start(device: &ProtocolObject<dyn MTLDevice>) -> Fnv128 {
    static OS: OnceLock<String> = OnceLock::new();
    let os = OS.get_or_init(|| {
        NSProcessInfo::processInfo()
            .operatingSystemVersionString()
            .to_string()
    });
    let mut h = Fnv128::new();
    h.field(FORMAT)
        .field(device.name().to_string().as_bytes())
        .field(os.as_bytes());
    h
}

/// A fast identity for a converted shader (metallib bytes and entry point), for pipeline keys.
pub fn library_id(metallib: &[u8], entry: &str) -> u128 {
    use std::hash::{BuildHasher, Hasher};
    // Two SipHash runs with fixed, different keys: 128 bits, ~10x faster than byte-wise FNV-128.
    let run = |seed: u64| {
        let mut s =
            std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default()
                .build_hasher();
        s.write_u64(seed);
        s.write(metallib);
        s.write(entry.as_bytes());
        s.finish()
    };
    (run(0x6d34_6478_6c69_6231) as u128) << 64 | run(0x7073_6f2d_6964_2d32) as u128
}

struct WeakState<T: ?Sized + objc2::Message>(Option<Weak<T>>);
unsafe impl<T: ?Sized + objc2::Message> Send for WeakState<T> {}
unsafe impl<T: ?Sized + objc2::Message> Sync for WeakState<T> {}

/// Key -> the Metal pipeline made for it. Each key has its own lock, held while the pipeline is made, so
/// a concurrent request for the same key waits and reuses it instead of compiling it again.
type Slots<T> = Mutex<HashMap<u128, Arc<Mutex<WeakState<T>>>>>;
static RENDER: OnceLock<Slots<ProtocolObject<dyn MTLRenderPipelineState>>> = OnceLock::new();
static COMPUTE: OnceLock<Slots<ProtocolObject<dyn MTLComputePipelineState>>> = OnceLock::new();

fn dedupe<T: objc2::Message, E>(
    slots: &Slots<T>,
    key: u128,
    make: impl FnOnce() -> Result<Retained<T>, E>,
) -> Result<Retained<T>, E> {
    let slot = slots
        .lock()
        .unwrap()
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(WeakState(None))))
        .clone();
    let mut g = match slot.try_lock() {
        Ok(g) => g,
        Err(_) => crate::stats::timed(crate::stats::PSO_DEDUPE_WAIT, || slot.lock().unwrap()),
    };
    if let Some(s) = g.0.as_ref().and_then(|w| w.load()) {
        crate::stats::count(crate::stats::PSO_DEDUPE, 1);
        return Ok(s);
    }
    let s = make()?;
    g.0 = Some(Weak::from_retained(&s));
    Ok(s)
}

fn path(key: u128) -> Option<PathBuf> {
    let Mode::Archive(d) = mode() else {
        return None;
    };
    let k = format!("{key:032x}");
    Some(d.join(&k[..2]).join(&k[2..]))
}

fn url(p: &std::path::Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()))
}

fn open(
    device: &ProtocolObject<dyn MTLDevice>,
    key: u128,
) -> Option<Retained<ProtocolObject<dyn MTLBinaryArchive>>> {
    let p = path(key)?;
    if !p.exists() {
        return None;
    }
    let d = MTLBinaryArchiveDescriptor::new();
    d.setUrl(Some(&url(&p)));
    crate::stats::timed(crate::stats::PSO_ARCHIVE_OPEN, || {
        device.newBinaryArchiveWithDescriptor_error(&d).ok()
    })
}

/// A descriptor to add to a new archive, copied so the caller can keep changing its own.
enum Job {
    Render(Retained<MTLRenderPipelineDescriptor>),
    Mesh(Retained<MTLMeshRenderPipelineDescriptor>),
    Compute(Retained<MTLComputePipelineDescriptor>),
}
struct Store(crate::device::Mtl<ProtocolObject<dyn MTLDevice>>, u128, Job);
// Descriptors are copies only this job touches; MTLDevice and MTLBinaryArchive are thread-safe.
unsafe impl Send for Store {}

/// Archives are written by background threads: adding a pipeline to an archive costs ~17 ms (M5 Max)
/// on top of the compile, which the creating thread (often the game's loader) shouldn't wait for.
/// Jobs still queued at exit are lost; the next run compiles those pipelines and stores them then.
fn store(device: &ProtocolObject<dyn MTLDevice>, key: u128, job: Job) {
    if path(key).is_none() {
        return;
    }
    static TX: OnceLock<Mutex<std::sync::mpsc::Sender<Store>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Store>();
        let rx = std::sync::Arc::new(Mutex::new(rx));
        for i in 0..2 {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("m4dx-pso-store-{i}"))
                .spawn(move || {
                    loop {
                        let Ok(Store(device, key, job)) = rx.lock().unwrap().recv() else {
                            break;
                        };
                        objc2::rc::autoreleasepool(|_| write(&device, key, &job));
                        PENDING.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
        }
        Mutex::new(tx)
    });
    PENDING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _ = tx
        .lock()
        .unwrap()
        .send(Store(crate::device::Mtl(device.retain()), key, job));
}

static PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Waits until queued archives are written (m4dx-replay, before exiting).
pub fn wait_stores() {
    while PENDING.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Writes a new archive for `key` holding `job`'s pipeline. Atomic (temporary file + rename).
fn write(device: &ProtocolObject<dyn MTLDevice>, key: u128, job: &Job) {
    let Some(p) = path(key) else { return };
    crate::stats::timed(crate::stats::PSO_ARCHIVE_STORE, || {
        let d = MTLBinaryArchiveDescriptor::new();
        let Ok(a) = device.newBinaryArchiveWithDescriptor_error(&d) else {
            return;
        };
        let r = match job {
            Job::Render(d) => a.addRenderPipelineFunctionsWithDescriptor_error(d),
            Job::Mesh(d) => a.addMeshRenderPipelineFunctionsWithDescriptor_error(d),
            Job::Compute(d) => a.addComputePipelineFunctionsWithDescriptor_error(d),
        };
        if let Err(e) = r {
            if crate::env_flags::trace() {
                eprintln!("m4dx: pipeline archive {key:032x}: {e:?}");
            }
            return;
        }
        let Some(parent) = p.parent() else { return };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let tmp = parent.join(format!(
            ".tmp-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if a.serializeToURL_error(&url(&tmp)).is_err() || std::fs::rename(&tmp, &p).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    });
}

/// Metal's compiler service went away during this compilation. It serves every thread: one shader that
/// crashes it also fails the pipelines the other threads compile at that moment ("Compilation failed due
/// to an interrupted connection: XPC_ERROR_CONNECTION_INTERRUPTED"), which are fine by themselves.
fn interrupted(e: &str) -> bool {
    e.contains("XPC_ERROR_CONNECTION_INTERRUPTED") || e.contains("XPC_ERROR_CONNECTION_INVALID")
}

/// Runs `create`, again if the compiler service was interrupted. The repeats run one at a time, so a shader
/// that crashes the service can't fail another repeat; it gives up itself after the second.
fn retry_interrupted<T, E>(
    create: impl Fn() -> Result<T, E>,
    text: impl Fn(&E) -> String,
    waits: &[std::time::Duration],
) -> Result<T, E> {
    static ONE: Mutex<()> = Mutex::new(());
    let mut r = create();
    for wait in waits {
        match &r {
            Err(e) if interrupted(&text(e)) => {}
            _ => return r,
        }
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        std::thread::sleep(*wait);
        r = create();
        eprintln!(
            "m4dx: Metal's compiler service was interrupted; pipeline compiled again: {}",
            if r.is_ok() { "ok" } else { "failed" }
        );
    }
    r
}

/// A Metal pipeline creation, with `retry_interrupted`.
pub fn compile<T>(create: impl Fn() -> Result<T, Retained<NSError>>) -> Result<T, Retained<NSError>> {
    let ms = std::time::Duration::from_millis;
    retry_interrupted(create, |e| e.localizedDescription().to_string(), &[ms(200), ms(1000)])
}

/// Which pipeline-creation call a descriptor goes to.
pub enum RenderDesc<'a> {
    Render(&'a MTLRenderPipelineDescriptor),
    Mesh(&'a MTLMeshRenderPipelineDescriptor),
}

impl RenderDesc<'_> {
    fn set_archives(&self, a: Option<&NSArray<ProtocolObject<dyn MTLBinaryArchive>>>) {
        match self {
            RenderDesc::Render(d) => d.setBinaryArchives(a),
            RenderDesc::Mesh(d) => d.setBinaryArchives(a),
        }
    }
    fn create(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
        o: MTLPipelineOption,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, Retained<NSError>> {
        match self {
            // The call pipeline.rs always made, when there's no archive.
            RenderDesc::Render(d) if o == MTLPipelineOption::None => {
                device.newRenderPipelineStateWithDescriptor_error(d)
            }
            RenderDesc::Render(d) => {
                device.newRenderPipelineStateWithDescriptor_options_reflection_error(d, o, None)
            }
            RenderDesc::Mesh(d) => {
                device.newRenderPipelineStateWithMeshDescriptor_options_reflection_error(d, o, None)
            }
        }
    }
    fn job(&self) -> Job {
        match self {
            RenderDesc::Render(d) => Job::Render(d.copy()),
            RenderDesc::Mesh(d) => Job::Mesh(d.copy()),
        }
    }
}

/// Creates (or reuses) the render pipeline state for `desc`; `key` must cover everything `desc` was
/// built from. Without the cache this is exactly the plain Metal call.
pub fn render(
    device: &ProtocolObject<dyn MTLDevice>,
    desc: RenderDesc,
    key: Option<u128>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, Retained<NSError>> {
    let plain = || {
        crate::stats::timed(crate::stats::MTL_PIPELINE, || {
            compile(|| desc.create(device, MTLPipelineOption::None))
        })
    };
    let Some(key) = key.filter(|_| enabled()) else {
        return plain();
    };
    dedupe(RENDER.get_or_init(Default::default), key, || {
        let mut from_archive = None;
        if let Some(a) = open(device, key) {
            desc.set_archives(Some(&NSArray::from_retained_slice(&[a])));
            from_archive = crate::stats::timed(crate::stats::PSO_ARCHIVE, || {
                desc.create(device, MTLPipelineOption::FailOnBinaryArchiveMiss)
            })
            .ok();
            if from_archive.is_none() {
                crate::stats::count(crate::stats::PSO_ARCHIVE_MISS, 1);
            }
            desc.set_archives(None);
        }
        let s = match from_archive {
            Some(s) => s,
            None => {
                let s = plain()?;
                store(device, key, desc.job());
                s
            }
        };
        Ok(s)
    })
}

/// Compute counterpart of `render` (the descriptor holds only the function).
pub fn compute(
    device: &ProtocolObject<dyn MTLDevice>,
    f: &ProtocolObject<dyn MTLFunction>,
    key: u128,
) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, Retained<NSError>> {
    dedupe(COMPUTE.get_or_init(Default::default), key, || {
        let d = MTLComputePipelineDescriptor::new();
        d.setComputeFunction(Some(f));
        let create =
            |o| device.newComputePipelineStateWithDescriptor_options_reflection_error(&d, o, None);
        let mut from_archive = None;
        if let Some(a) = open(device, key) {
            d.setBinaryArchives(Some(&NSArray::from_retained_slice(&[a])));
            from_archive = crate::stats::timed(crate::stats::PSO_ARCHIVE, || {
                create(MTLPipelineOption::FailOnBinaryArchiveMiss)
            })
            .ok();
            if from_archive.is_none() {
                crate::stats::count(crate::stats::PSO_ARCHIVE_MISS, 1);
            }
            d.setBinaryArchives(None);
        }
        let s = match from_archive {
            Some(s) => s,
            None => {
                let s = crate::stats::timed(crate::stats::MTL_PIPELINE, || {
                    compile(|| create(MTLPipelineOption::None))
                })?;
                store(device, key, Job::Compute(d.copy()));
                s
            }
        };
        Ok(s)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    const XPC: &str = "Compilation failed due to an interrupted connection: XPC_ERROR_CONNECTION_INTERRUPTED. This error occurred after multiple retries.";

    /// `fails` interrupted attempts, then `then`: the result and the number of attempts.
    fn run(fails: u32, then: Result<u32, &'static str>) -> (Result<u32, &'static str>, u32) {
        let n = Cell::new(0);
        let r = retry_interrupted(
            || {
                n.set(n.get() + 1);
                if n.get() <= fails { Err(XPC) } else { then }
            },
            |e| e.to_string(),
            &[Duration::ZERO; 2],
        );
        (r, n.get())
    }

    #[test]
    fn interrupted_compilations_run_again() {
        assert_eq!(run(0, Ok(7)), (Ok(7), 1));
        assert_eq!(run(1, Ok(7)), (Ok(7), 2));
        assert_eq!(run(2, Ok(7)), (Ok(7), 3));
        // The shader that crashes the service ends.
        assert_eq!(run(9, Ok(7)), (Err(XPC), 3));
        // Other errors are final, on the first attempt and on a repeat.
        assert_eq!(run(0, Err("not compatible")), (Err("not compatible"), 1));
        assert_eq!(run(1, Err("not compatible")), (Err("not compatible"), 2));
    }
}
