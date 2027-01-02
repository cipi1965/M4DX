// SPDX-License-Identifier: LGPL-3.0-or-later
//! The one Wine-specific piece of the swapchain: a CAMetalLayer on a Wine window (decisions.md, rule 5).
//!
//! Two ways in, tried in this order (`M4DX_MACVIEW=auto`, the default):
//!
//! 1. **macdrv** (`M4DX_MACVIEW=macdrv`): CrossOver's winemac exports a `macdrv_functions` table (layout as used
//!    by DXMT, src/winemetal/unix/winemetal_unix.c, LGPL-2.1-or-later, Copyright (c) 2023-2026 Feifan He for
//!    CodeWeavers). `macdrv_view_create_metal_view` puts a `WineMetalView` in the window's client view. This is
//!    what CrossOver 26 uses, unchanged.
//! 2. **AppKit** (`M4DX_MACVIEW=appkit`): for a winemac without that table. Upstream Wine builds its unix
//!    libraries with `-fvisibility=hidden`, so neither the table nor `get_win_data` & co. are exported, and its
//!    `struct macdrv_win_data` has a different layout from CrossOver's (Wine 11.0: `hwnd, cocoa_window,
//!    client_view, rects, ...`), so DXMT's second fallback (dlsym of the single functions, then reading
//!    `client_cocoa_view`) would read the wrong field there. Instead we find the Cocoa window through AppKit:
//!    every winemac window is a `WineWindow` with an `hwnd` property (Wine and CrossOver alike), so on the main
//!    thread we look for the `NSApp.windows` entry whose `-hwnd` is the swapchain's window (or its root window,
//!    from win32u's exported `NtUserGetAncestor`, for a child window) and add our own layer-hosting NSView with
//!    a CAMetalLayer to its content view. Nothing of winemac's private API or struct layouts is used.
//!
//! The layer is created on the calling thread and returned at once; the AppKit work is queued to the main
//! thread (`dispatch_async`), so a thread that the main thread is waiting for (winemac queries) can't deadlock.
//! Presents before the view is attached render into the unattached layer and aren't shown. The layer's
//! properties are set on that thread too, which has no run loop to commit Core Animation's implicit
//! transaction, so `layer_configured` flushes it (without that the window stays blank). After attaching, the
//! window gets `-windowDidDrawContent` like winemac's own Metal view does.
//!
//! Checked on CrossOver 26.3 with `M4DX_MACVIEW=appkit`: tools/run-tests.sh and the HelloWorld samples pass,
//! and a screenshot of D3D12HelloTriangle's window shows the triangle.
use std::ffi::c_void;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel};
use objc2_core_foundation::CGRect;
use objc2_foundation::NSString;
use objc2_quartz_core::CAMetalLayer;

#[repr(C)]
struct MacdrvWinData {
    hwnd: *mut c_void,
    cocoa_window: *mut c_void,
    cocoa_view: *mut c_void,
    client_cocoa_view: *mut c_void,
}

#[repr(C)]
struct MacdrvFunctions {
    init_display_devices: Option<unsafe extern "C" fn(i32)>,
    get_win_data: Option<unsafe extern "C" fn(*mut c_void) -> *mut MacdrvWinData>,
    release_win_data: Option<unsafe extern "C" fn(*mut MacdrvWinData)>,
    get_cocoa_window: Option<unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void>,
    create_metal_device: Option<unsafe extern "C" fn() -> *mut c_void>,
    release_metal_device: Option<unsafe extern "C" fn(*mut c_void)>,
    view_create_metal_view: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    view_get_metal_layer: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    view_release_metal_view: Option<unsafe extern "C" fn(*mut c_void)>,
    on_main_thread: Option<unsafe extern "C" fn(*mut c_void)>,
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

fn main_async(ctx: *mut c_void, work: extern "C" fn(*mut c_void)) {
    unsafe { dispatch_async_f(&raw const _dispatch_main_q as *mut c_void, ctx, work) };
}

/// `main_async` for winemac's Metal view. The view is kept alive until `work` has run: winemac's release goes through its own
/// main-thread queue, which has no order with libdispatch's, so a swapchain released right after its creation can be faster.
fn view_async(view: *mut c_void, work: extern "C" fn(*mut c_void)) {
    struct Ctx {
        view: *mut AnyObject,
        work: extern "C" fn(*mut c_void),
    }
    extern "C" fn run(ctx: *mut c_void) {
        let c = unsafe { Box::from_raw(ctx as *mut Ctx) };
        (c.work)(c.view as *mut c_void);
        let _: () = unsafe { msg_send![c.view, release] };
    }
    let view = view as *mut AnyObject;
    let _: *mut AnyObject = unsafe { msg_send![view, retain] };
    main_async(Box::into_raw(Box::new(Ctx { view, work })) as *mut c_void, run);
}

fn macdrv() -> Option<&'static MacdrvFunctions> {
    let p = unsafe { dlsym(RTLD_DEFAULT, c"macdrv_functions".as_ptr()) };
    unsafe { (p as *const MacdrvFunctions).as_ref() }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Auto,
    Macdrv,
    AppKit,
}

fn mode() -> Mode {
    static M: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *M.get_or_init(|| match std::env::var("M4DX_MACVIEW").as_deref().map(str::trim) {
        Ok("macdrv") => Mode::Macdrv,
        Ok("appkit") => Mode::AppKit,
        Ok("auto") | Ok("") | Err(_) => Mode::Auto,
        Ok(other) => {
            eprintln!("m4dx: M4DX_MACVIEW={other} unknown (auto|macdrv|appkit), using auto");
            Mode::Auto
        }
    })
}

/// The view that holds the swapchain's CAMetalLayer.
pub enum MetalView {
    /// A `WineMetalView` from `macdrv_functions`.
    Macdrv(usize),
    /// Our own NSView (`Box<OwnView>` pointer, owned by the main queue's blocks).
    AppKit(usize),
}

/// AppKit path: what the main-thread blocks share. Only the main thread touches it after `create`.
struct OwnView {
    hwnd: usize,
    root: usize,
    /// +1 reference, released by `detach`.
    layer: *mut AnyObject,
    /// The NSView once attached (+1, from alloc/init), else null.
    view: *mut AnyObject,
}

impl MetalView {
    /// A CAMetalLayer on `hwnd`'s window, with `device` (a retained `id<MTLDevice>` pointer) as its device.
    pub fn create(hwnd: u64, device: *mut c_void) -> Result<(MetalView, Retained<CAMetalLayer>), &'static str> {
        let table = macdrv().filter(|f| {
            f.get_win_data.is_some() && f.release_win_data.is_some() && f.view_create_metal_view.is_some() && f.view_get_metal_layer.is_some()
        });
        match (mode(), table) {
            (Mode::Macdrv, None) => Err("macdrv_functions not found (M4DX_MACVIEW=macdrv needs CrossOver's winemac)"),
            (Mode::Macdrv | Mode::Auto, Some(f)) => create_macdrv(f, hwnd, device),
            (Mode::AppKit, _) | (Mode::Auto, None) => create_appkit(hwnd),
        }
    }

    /// After the caller set the layer's properties on its own (Wine) thread: commit them. A thread without a
    /// run loop never commits its implicit Core Animation transaction, so a layer made and set up here would
    /// reach the screen without them (AppKit path only; winemac's layer was made on the main thread).
    pub fn layer_configured(&self) {
        if let MetalView::AppKit(_) = self {
            if let Some(cls) = AnyClass::get(c"CATransaction") {
                let _: () = unsafe { msg_send![cls, flush] };
            }
        }
    }

    /// Stereo cursor: asks the main thread to store the view's frame on screen (points, bottom-left origin)
    /// for `screen_rect`.
    pub fn track_screen_rect(&self) {
        match *self {
            MetalView::Macdrv(v) => view_async(v as *mut c_void, store_rect_view),
            MetalView::AppKit(ctx) => main_async(ctx as *mut c_void, store_rect_own),
        }
    }

    /// Re-fits the view to its superview on the main thread (window style/size changes after creation).
    pub fn refit(&self) {
        match *self {
            MetalView::Macdrv(v) => view_async(v as *mut c_void, fill_superview),
            MetalView::AppKit(ctx) => main_async(ctx as *mut c_void, refit_own),
        }
    }
}

impl Drop for MetalView {
    fn drop(&mut self) {
        match *self {
            MetalView::Macdrv(v) => {
                if let Some(rel) = macdrv().and_then(|f| f.view_release_metal_view) {
                    unsafe { rel(v as *mut c_void) };
                }
            }
            MetalView::AppKit(ctx) => main_async(ctx as *mut c_void, detach_own),
        }
    }
}

fn create_macdrv(f: &MacdrvFunctions, hwnd: u64, device: *mut c_void) -> Result<(MetalView, Retained<CAMetalLayer>), &'static str> {
    let (get, rel, create_view, get_layer) =
        (f.get_win_data.unwrap(), f.release_win_data.unwrap(), f.view_create_metal_view.unwrap(), f.view_get_metal_layer.unwrap());
    let (view, layer_ptr) = unsafe {
        let data = get(hwnd as usize as *mut c_void);
        if data.is_null() {
            return Err("no mac window data for HWND");
        }
        let view = create_view((*data).client_cocoa_view, device);
        rel(data);
        if view.is_null() {
            return Err("macdrv_view_create_metal_view failed");
        }
        // AppKit only on the main thread: keep the Metal view covering the client view. Games that turn
        // a captioned window borderless after creating the swapchain (HZD) otherwise show the old
        // client area with a white margin around it.
        view_async(view, fill_superview);
        (view, get_layer(view))
    };
    let layer: Retained<CAMetalLayer> = unsafe { Retained::retain(layer_ptr as *mut CAMetalLayer) }.ok_or("no CAMetalLayer")?;
    Ok((MetalView::Macdrv(view as usize), layer))
}

/// win32u's `NtUserGetAncestor(hwnd, GA_ROOT)`, if win32u exports it (it does in Wine and CrossOver); else `hwnd`.
/// Called on the app's (Wine) thread, never on the main thread.
fn root_window(hwnd: usize) -> usize {
    type GetAncestor = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;
    const GA_ROOT: u32 = 2;
    let p = unsafe { dlsym(RTLD_DEFAULT, c"NtUserGetAncestor".as_ptr()) };
    if p.is_null() {
        return hwnd;
    }
    let f: GetAncestor = unsafe { std::mem::transmute(p) };
    let r = unsafe { f(hwnd as *mut c_void, GA_ROOT) } as usize;
    if r == 0 { hwnd } else { r }
}

fn create_appkit(hwnd: u64) -> Result<(MetalView, Retained<CAMetalLayer>), &'static str> {
    if AnyClass::get(c"NSApplication").is_none() {
        return Err("no AppKit in this process (no winemac?)");
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| eprintln!("m4dx: window hookup through AppKit (M4DX_MACVIEW={:?}, macdrv_functions {})", mode(), if macdrv().is_some() { "present" } else { "absent" }));
    let hwnd = hwnd as usize;
    let layer = CAMetalLayer::new();
    // As winemac's WineMetalView does: opaque, black until the first frame, nearest-neighbour scaling.
    unsafe {
        let l = Retained::as_ptr(&layer) as *mut AnyObject;
        let _: () = msg_send![l, setOpaque: true];
        let _: () = msg_send![l, setMagnificationFilter: &*NSString::from_str("nearest")];
    }
    let ctx = Box::into_raw(Box::new(OwnView {
        hwnd,
        root: root_window(hwnd),
        layer: Retained::into_raw(layer.clone()) as *mut AnyObject,
        view: std::ptr::null_mut(),
    }));
    main_async(ctx as *mut c_void, attach_own);
    Ok((MetalView::AppKit(ctx as usize), layer))
}

/// Main thread: the `WineWindow` (any NSWindow answering `-hwnd`) whose hwnd is `hwnd`, or null.
unsafe fn find_wine_window(hwnd: usize) -> *mut AnyObject {
    let Some(app_cls) = AnyClass::get(c"NSApplication") else { return std::ptr::null_mut() };
    unsafe {
        let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
        if app.is_null() {
            return std::ptr::null_mut();
        }
        let windows: *mut AnyObject = msg_send![app, windows];
        let n: usize = if windows.is_null() { 0 } else { msg_send![windows, count] };
        for i in 0..n {
            let w: *mut AnyObject = msg_send![windows, objectAtIndex: i];
            let answers: bool = msg_send![w, respondsToSelector: sel!(hwnd)];
            if !answers {
                continue;
            }
            let h: *mut c_void = msg_send![w, hwnd];
            if h as usize == hwnd {
                return w;
            }
        }
    }
    std::ptr::null_mut()
}

extern "C" fn attach_own(ctx: *mut c_void) {
    let ctx = unsafe { &mut *(ctx as *mut OwnView) };
    unsafe {
        let mut win = find_wine_window(ctx.hwnd);
        if win.is_null() && ctx.root != ctx.hwnd {
            win = find_wine_window(ctx.root);
        }
        if win.is_null() {
            eprintln!("m4dx: AppKit hookup: no Cocoa window for HWND {:#x} (root {:#x}); presents won't be shown", ctx.hwnd, ctx.root);
            return;
        }
        let content: *mut AnyObject = msg_send![win, contentView];
        let Some(view_cls) = AnyClass::get(c"NSView") else { return };
        if content.is_null() {
            eprintln!("m4dx: AppKit hookup: window of HWND {:#x} has no content view", ctx.hwnd);
            return;
        }
        if crate::env_on("M4DX_TRACE_VIEW") {
            let subs: *mut AnyObject = msg_send![content, subviews];
            let n: usize = if subs.is_null() { 0 } else { msg_send![subs, count] };
            let names: Vec<String> = (0..n)
                .map(|i| {
                    let v: *mut AnyObject = msg_send![subs, objectAtIndex: i];
                    let f: CGRect = msg_send![v, frame];
                    format!("{} {:?}", (*v).class().name().to_string_lossy(), f)
                })
                .collect();
            let number: isize = msg_send![win, windowNumber];
            eprintln!("m4dx: AppKit hookup: HWND {:#x} window {} #{number} content {} subviews {:?}", ctx.hwnd,
                (*win).class().name().to_string_lossy(), (*content).class().name().to_string_lossy(), names);
        }
        let bounds: CGRect = msg_send![content, bounds];
        let view: *mut AnyObject = msg_send![view_cls, alloc];
        let view: *mut AnyObject = msg_send![view, initWithFrame: bounds];
        if view.is_null() {
            return;
        }
        // Layer-hosting view: set the layer before wantsLayer.
        let _: () = msg_send![view, setLayer: ctx.layer];
        let _: () = msg_send![view, setWantsLayer: true];
        let _: () = msg_send![content, setAutoresizesSubviews: true];
        // Below any other subview, as winemac puts its WineMetalView (NSWindowBelow = -1).
        let _: () = msg_send![content, addSubview: view, positioned: -1isize, relativeTo: std::ptr::null_mut::<AnyObject>()];
        ctx.view = view;
        fill_superview(view as *mut c_void);
        // What winemac's newMetalViewWithDevice does after adding its view (WineWindow only).
        let answers: bool = msg_send![win, respondsToSelector: sel!(windowDidDrawContent)];
        if answers {
            let _: () = msg_send![win, windowDidDrawContent];
        }
    }
}

/// The last frame stored by `track_screen_rect` (f32 bits: x, y, w, h); all zero until the first.
static SCREEN_RECT: [std::sync::atomic::AtomicU32; 4] = [const { std::sync::atomic::AtomicU32::new(0) }; 4];

pub fn screen_rect() -> Option<[f64; 4]> {
    let r = SCREEN_RECT.each_ref().map(|a| f32::from_bits(a.load(std::sync::atomic::Ordering::Relaxed)) as f64);
    (r[2] > 0.0 && r[3] > 0.0).then_some(r)
}

/// `dlsym(RTLD_DEFAULT, name)`.
pub unsafe fn dlsym_default(name: &std::ffi::CStr) -> *mut c_void {
    unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) }
}

unsafe fn store_rect(view: *mut AnyObject) {
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return;
        }
        let b: CGRect = msg_send![view, bounds];
        let r: CGRect = msg_send![view, convertRect: b, toView: std::ptr::null_mut::<AnyObject>()];
        let s: CGRect = msg_send![win, convertRectToScreen: r];
        for (a, v) in SCREEN_RECT.iter().zip([s.origin.x, s.origin.y, s.size.width, s.size.height]) {
            a.store((v as f32).to_bits(), std::sync::atomic::Ordering::Relaxed);
        }
    }
}

extern "C" fn store_rect_view(view: *mut c_void) {
    unsafe { store_rect(view as *mut AnyObject) }
}

extern "C" fn store_rect_own(ctx: *mut c_void) {
    let ctx = unsafe { &*(ctx as *const OwnView) };
    if !ctx.view.is_null() {
        unsafe { store_rect(ctx.view) }
    }
}

extern "C" fn refit_own(ctx: *mut c_void) {
    let ctx = unsafe { &*(ctx as *const OwnView) };
    if !ctx.view.is_null() {
        fill_superview(ctx.view as *mut c_void);
    }
}

extern "C" fn detach_own(ctx: *mut c_void) {
    let ctx = unsafe { Box::from_raw(ctx as *mut OwnView) };
    unsafe {
        if !ctx.view.is_null() {
            let _: () = msg_send![ctx.view, removeFromSuperview];
            let _: () = msg_send![ctx.view, release];
        }
        if !ctx.layer.is_null() {
            let _: () = msg_send![ctx.layer, release];
        }
    }
}

/// Main thread: size the Metal view to its superview (Wine's client view) and let it follow resizes.
/// If the window fills its screen, cover the whole window instead: games that go "borderless" by making
/// a captioned window larger than the screen (frame off-screen, HZD) get clamped to the screen by macOS,
/// and the frame would show as a white margin around the client area.
extern "C" fn fill_superview(view: *mut c_void) {
    unsafe {
        let view = view as *mut AnyObject;
        let sup: *mut AnyObject = msg_send![view, superview];
        if sup.is_null() {
            return;
        }
        let mut target: CGRect = msg_send![sup, bounds];
        let win: *mut AnyObject = msg_send![view, window];
        if !win.is_null() {
            let wf: CGRect = msg_send![win, frame];
            let screen: *mut AnyObject = msg_send![win, screen];
            let content: *mut AnyObject = msg_send![win, contentView];
            if !screen.is_null() && !content.is_null() {
                let sf: CGRect = msg_send![screen, frame];
                let fills = (wf.size.width - sf.size.width).abs() < 1.0 && (wf.size.height - sf.size.height).abs() < 1.0;
                if fills {
                    let cb: CGRect = msg_send![content, bounds];
                    target = msg_send![sup, convertRect: cb, fromView: content];
                }
            }
        }
        let old: CGRect = msg_send![view, frame];
        if crate::env_on("M4DX_TRACE_VIEW") {
            eprintln!("m4dx: metal view {:?} -> {:?}", old, target);
        }
        if old != target {
            let _: () = msg_send![view, setFrame: target];
        }
        let _: () = msg_send![view, setAutoresizingMask: 18usize]; // NSViewWidthSizable | NSViewHeightSizable
    }
}
