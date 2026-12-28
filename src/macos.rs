//! Native macOS overlay window, modifier release monitor, and AppKit event loop.
//!
//! Renders the exact premultiplied RGBA `tiny_skia::Pixmap` from `render.rs` into a
//! borderless, floating, non-activating centered `NSPanel` via CoreGraphics (`CGImage`),
//! releasing pixel buffer memory whenever the overlay hides.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_short, c_void};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSGraphicsContext, NSPanel,
    NSPopUpMenuWindowLevel, NSScreen, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{
    CFData, CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, CGPoint, CGRect, CGSize,
    kCFRunLoopCommonModes, kCFRunLoopDefaultMode,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGContext,
    CGDataProvider, CGEvent, CGEventFlags, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType, CGImage, CGImageAlphaInfo,
};
use objc2_foundation::{
    NSDate, NSDefaultRunLoopMode, NSPoint, NSProcessInfo, NSRect, NSSize, NSString,
};
use tiny_skia::{IntSize, Pixmap};

use crate::config::Config;
use crate::ipc::IpcServer;
use crate::qtile_rs::{QtileRsClient, QtileRsSubscriber, SharedMruState};
use crate::render::{CardRect, FrameHitMap, HitTarget, Renderer};
use crate::state::{
    AltKeyEvent, MessageType, Response, SwitcherAction, SwitcherState, WindowEntry,
};
use crate::ui::{QtileCommand, WmBackend};

const MIDDLE_MOUSE_BUTTON: isize = 2;
const WAKE_EVENT_SUBTYPE: c_short = 0x5141;

#[inline]
fn encode_wake_id(id: u64) -> (isize, isize) {
    ((id & 0xffff_ffff) as isize, (id >> 32) as isize)
}

#[inline]
fn decode_wake_id(data1: isize, data2: isize) -> u64 {
    (((data2 as u32) as u64) << 32) | ((data1 as u32) as u64)
}

/// Thread-safe batch store keyed by opaque wakeup ID so each AppKit `ApplicationDefined`
/// wakeup drains only the bounded batch posted with that wakeup.
struct WakeBatchQueue<T> {
    next_id: AtomicU64,
    batches: Mutex<HashMap<u64, Vec<T>>>,
}

impl<T> WakeBatchQueue<T> {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            batches: Mutex::new(HashMap::new()),
        }
    }

    fn push_batch(&self, batch: Vec<T>) -> Option<u64> {
        if batch.is_empty() {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.batches.lock().unwrap().insert(id, batch);
        Some(id)
    }

    fn take_batch(&self, id: u64) -> Vec<T> {
        self.batches.lock().unwrap().remove(&id).unwrap_or_default()
    }
}

/// Pointer event resolved immediately to the displayed stable window ID at event time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WidPointerEvent {
    Move(Option<String>),
    Leave,
    LeftClick(HitTarget),
    MiddleClick(HitTarget),
}

#[inline]
fn system_uptime() -> f64 {
    autoreleasepool(|_| NSProcessInfo::processInfo().systemUptime())
}

/// Convert a top-down (`y = 0` at top) view height and AppKit bottom-up `y` to top-down `y`.
#[inline]
pub fn flip_y(view_height: f64, appkit_y: f64) -> f32 {
    (view_height - appkit_y) as f32
}

/// Convert modifier held-state transitions into `AltKeyEvent`.
#[inline]
pub fn diff_modifier_flags(prev_held: bool, now_held: bool) -> Option<AltKeyEvent> {
    match (prev_held, now_held) {
        (false, true) => Some(AltKeyEvent::Pressed),
        (true, false) => Some(AltKeyEvent::Released),
        _ => None,
    }
}

/// Returns true when either Option (Alt) or Command is currently held in `flags`.
#[inline]
pub fn is_switcher_modifier_held(flags: CGEventFlags) -> bool {
    flags.contains(CGEventFlags::MaskAlternate) || flags.contains(CGEventFlags::MaskCommand)
}

/// Build a CoreGraphics `CGImage` from a `tiny_skia::Pixmap` (premultiplied RGBA8888).
pub fn pixmap_to_cgimage(pixmap: &Pixmap) -> Option<CFRetained<CGImage>> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let bytes_per_row = w.checked_mul(4)?;
    let data = CFData::from_bytes(pixmap.data());
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let color_space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0);
    unsafe {
        CGImage::new(
            w,
            h,
            8,
            32,
            bytes_per_row,
            Some(&color_space),
            bitmap_info,
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
}

/// Resolve an application bundle path on macOS by its bundle identifier (e.g. `com.apple.Safari`).
pub fn find_app_by_bundle_id(bundle_id: &str) -> Option<PathBuf> {
    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let ns_id = NSString::from_str(bundle_id);
        let url = workspace.URLForApplicationWithBundleIdentifier(&ns_id)?;
        let path = url.path()?;
        let pb = PathBuf::from(path.to_string());
        pb.is_dir().then_some(pb)
    })
}

/// Render a macOS file or `.app` bundle icon via `NSWorkspace` into a premultiplied `Pixmap`.
pub fn render_file_icon(path: &Path, target_px: u32) -> Option<Pixmap> {
    autoreleasepool(|_| {
        let path_str = path.to_str()?;
        let workspace = NSWorkspace::sharedWorkspace();
        let ns_path = NSString::from_str(path_str);
        let image = workspace.iconForFile(&ns_path);
        let cg_image = unsafe {
            image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
        }?;

        let size = target_px as usize;
        let bytes_per_row = size.checked_mul(4)?;
        let mut buf = vec![0u8; bytes_per_row.checked_mul(size)?];
        let color_space = CGColorSpace::new_device_rgb()?;
        let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0;

        let ctx = unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast::<c_void>(),
                size,
                size,
                8,
                bytes_per_row,
                Some(&color_space),
                bitmap_info,
            )
        }?;

        let rect = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(target_px as f64, target_px as f64),
        );
        CGContext::draw_image(Some(&ctx), rect, Some(&cg_image));
        Pixmap::from_vec(buf, IntSize::from_wh(target_px, target_px)?)
    })
}

/// Thread-safe wakeup signal that pairs each bounded background batch with a distinct
/// `ApplicationDefined` AppKit event carrying its wakeup ID.
#[derive(Clone)]
struct AppWaker {
    app_ptr: usize,
    queue: Arc<WakeBatchQueue<MacosEvent>>,
}

impl AppWaker {
    fn new(app: &NSApplication, queue: Arc<WakeBatchQueue<MacosEvent>>) -> Self {
        Self {
            app_ptr: (app as *const NSApplication) as usize,
            queue,
        }
    }

    fn post_event(&self, event: MacosEvent) {
        self.post_batch(vec![event]);
    }

    fn post_batch(&self, batch: Vec<MacosEvent>) {
        let Some(wake_id) = self.queue.push_batch(batch) else {
            return;
        };
        let (data1, data2) = encode_wake_id(wake_id);
        let posted = autoreleasepool(|_| {
            let ev = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::ApplicationDefined,
                NSPoint::new(0.0, 0.0),
                NSEventModifierFlags::empty(),
                0.0,
                0,
                None,
                WAKE_EVENT_SUBTYPE,
                data1,
                data2,
            );
            if let Some(ev) = ev {
                // AppKit guarantees `[NSApp postEvent:atStart:]` is thread-safe for waking the
                // main run loop. Use `atStart: false` so synthetic wakes never preempt already
                // queued native mouse clicks in AppKit's FIFO queue.
                unsafe {
                    let app = self.app_ptr as *const AnyObject;
                    let _: () = msg_send![app, postEvent: &*ev, atStart: false];
                }
                true
            } else {
                false
            }
        });
        if !posted {
            let _ = self.queue.take_batch(wake_id);
        }
    }
}

struct OverlayViewIvars {
    image: RefCell<Option<CFRetained<CGImage>>>,
    pending_image: RefCell<Option<CFRetained<CGImage>>>,
    hit_map: RefCell<FrameHitMap>,
    pointer_events: RefCell<Vec<WidPointerEvent>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OverlayViewIvars]
    struct OverlayView;

    impl OverlayView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let Some(ctx) = NSGraphicsContext::currentContext() else {
                return;
            };
            let painted_new = if let Some(next_img) = self.ivars().pending_image.borrow_mut().take()
            {
                *self.ivars().image.borrow_mut() = Some(next_img);
                true
            } else {
                false
            };
            let cg_ctx = ctx.CGContext();
            let bounds = self.bounds();
            let rect = CGRect::new(
                CGPoint::new(bounds.origin.x, bounds.origin.y),
                CGSize::new(bounds.size.width, bounds.size.height),
            );
            if let Some(ref img) = *self.ivars().image.borrow() {
                CGContext::draw_image(Some(&cg_ctx), rect, Some(img));
            }
            if painted_new {
                self.ivars()
                    .hit_map
                    .borrow_mut()
                    .commit_painted_frame(system_uptime());
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let (x, y) = self.event_point_top_down(event);
            let wid = self
                .hit_test_target(x, y, event.timestamp())
                .map(|target| target.wid);
            self.ivars()
                .pointer_events
                .borrow_mut()
                .push(WidPointerEvent::Move(wid));
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars()
                .pointer_events
                .borrow_mut()
                .push(WidPointerEvent::Leave);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let (x, y) = self.event_point_top_down(event);
            if let Some(target) = self.hit_test_target(x, y, event.timestamp()) {
                self.ivars()
                    .pointer_events
                    .borrow_mut()
                    .push(WidPointerEvent::LeftClick(target));
            }
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            if event.buttonNumber() == MIDDLE_MOUSE_BUTTON {
                let (x, y) = self.event_point_top_down(event);
                if let Some(target) = self.hit_test_target(x, y, event.timestamp()) {
                    self.ivars()
                        .pointer_events
                        .borrow_mut()
                        .push(WidPointerEvent::MiddleClick(target));
                }
            }
        }
    }
);

impl OverlayView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(OverlayViewIvars {
            image: RefCell::new(None),
            pending_image: RefCell::new(None),
            hit_map: RefCell::new(FrameHitMap::new()),
            pointer_events: RefCell::new(Vec::new()),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };

        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                mtm.alloc(),
                frame,
                options,
                Some(&view),
                None,
            )
        };
        view.addTrackingArea(&tracking);
        view
    }

    fn hit_test_target(&self, x: f32, y: f32, event_timestamp: f64) -> Option<HitTarget> {
        self.ivars()
            .hit_map
            .borrow()
            .hit_test(x, y, event_timestamp)
    }

    fn accepts_destructive_click(&self, target: &HitTarget) -> bool {
        self.ivars()
            .hit_map
            .borrow()
            .accepts_destructive_click(target)
    }

    fn event_point_top_down(&self, event: &NSEvent) -> (f32, f32) {
        let pt = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        (pt.x as f32, flip_y(bounds.size.height, pt.y))
    }

    fn stage_frame(&self, image: CFRetained<CGImage>, cards: Vec<(CardRect, String)>) {
        *self.ivars().pending_image.borrow_mut() = Some(image);
        self.ivars().hit_map.borrow_mut().stage_frame(cards);
        self.setNeedsDisplay(true);
    }

    fn clear_frame(&self) {
        *self.ivars().pending_image.borrow_mut() = None;
        *self.ivars().image.borrow_mut() = None;
        self.ivars().hit_map.borrow_mut().clear(system_uptime());
        let _ = self.drain_pointer_events();
        self.setNeedsDisplay(true);
    }

    fn drain_pointer_events(&self) -> Vec<WidPointerEvent> {
        std::mem::take(&mut *self.ivars().pointer_events.borrow_mut())
    }
}

/// Native macOS borderless, floating, non-activating centered overlay panel.
pub struct MacosOverlay {
    mtm: MainThreadMarker,
    panel: Retained<NSPanel>,
    view: Retained<OverlayView>,
    current_size: (u32, u32),
}

impl MacosOverlay {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let initial_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            initial_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setFloatingPanel(true);
        panel.setHidesOnDeactivate(false);
        panel.setLevel(NSPopUpMenuWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(false);
        panel.setAcceptsMouseMovedEvents(true);
        unsafe {
            panel.setReleasedWhenClosed(false);
        }

        let view = OverlayView::new(mtm, initial_rect);
        panel.setContentView(Some(&view));

        Self {
            mtm,
            panel,
            view,
            current_size: (0, 0),
        }
    }

    fn active_screen_visible_frame(&self) -> Option<NSRect> {
        let mouse = NSEvent::mouseLocation();
        let screens = NSScreen::screens(self.mtm);
        for i in 0..screens.count() {
            let screen = screens.objectAtIndex(i);
            let f = screen.frame();
            if mouse.x >= f.origin.x
                && mouse.x <= f.origin.x + f.size.width
                && mouse.y >= f.origin.y
                && mouse.y <= f.origin.y + f.size.height
            {
                return Some(screen.visibleFrame());
            }
        }
        NSScreen::mainScreen(self.mtm).map(|s| s.visibleFrame())
    }

    pub fn output_bounds(&self) -> Option<(u32, u32)> {
        let frame = self.active_screen_visible_frame()?;
        let w = frame.size.width.max(1.0) as u32;
        let h = frame.size.height.max(1.0) as u32;
        Some((w, h))
    }

    pub fn present(
        &mut self,
        pixmap: &Pixmap,
        displayed_cards: Vec<(CardRect, String)>,
    ) -> anyhow::Result<()> {
        let w = pixmap.width();
        let h = pixmap.height();
        let cg_image = pixmap_to_cgimage(pixmap).context("failed to build CGImage from Pixmap")?;

        let frame = if let Some(screen) = self.active_screen_visible_frame() {
            let x = screen.origin.x + (screen.size.width - w as f64) * 0.5;
            let y = screen.origin.y + (screen.size.height - h as f64) * 0.5;
            NSRect::new(NSPoint::new(x, y), NSSize::new(w as f64, h as f64))
        } else {
            NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(w as f64, h as f64))
        };

        if self.panel.frame() != frame || self.current_size != (w, h) {
            self.panel.setFrame_display(frame, false);
            self.view.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(w as f64, h as f64),
            ));
            self.current_size = (w, h);
        }

        self.view.stage_frame(cg_image, displayed_cards);
        self.panel.orderFrontRegardless();
        self.view.displayIfNeeded();
        Ok(())
    }

    /// Hide the panel without activating another app and release the backing pixel buffer.
    pub fn hide(&mut self) {
        self.panel.orderOut(None);
        self.view.clear_frame();
        self.current_size = (0, 0);
    }

    fn accepts_destructive_click(&self, target: &HitTarget) -> bool {
        self.view.accepts_destructive_click(target)
    }

    fn drain_pointer_events(&self) -> Vec<WidPointerEvent> {
        self.view.drain_pointer_events()
    }
}

struct TapContext {
    port_ptr: AtomicUsize,
    prev_held: AtomicBool,
    waker: AppWaker,
}

/// Reclaims a leaked `Box<TapContext>` exactly once after the tap is invalidated.
struct TapContextGuard(*mut TapContext);

impl Drop for TapContextGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                drop(Box::from_raw(self.0));
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

unsafe extern "C-unwind" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    if user_info.is_null() {
        return event.as_ptr();
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };

    if event_type == CGEventType::TapDisabledByTimeout
        || event_type == CGEventType::TapDisabledByUserInput
    {
        let raw_port = ctx.port_ptr.load(Ordering::Acquire);
        if raw_port != 0 {
            let port = unsafe { &*(raw_port as *const CFMachPort) };
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }

    if event_type == CGEventType::FlagsChanged {
        let flags = CGEvent::flags(Some(unsafe { event.as_ref() }));
        let now_held = is_switcher_modifier_held(flags);
        let prev_held = ctx.prev_held.swap(now_held, Ordering::Relaxed);
        if let Some(ev) = diff_modifier_flags(prev_held, now_held) {
            ctx.waker.post_event(MacosEvent::Alt(ev));
        }
    }

    event.as_ptr()
}

/// Wrapper allowing `CFRunLoopStop` to be called safely from another thread on drop.
struct SendRunLoop(CFRetained<CFRunLoop>);

// SAFETY: CoreFoundation explicitly documents `CFRunLoopStop` as thread-safe.
unsafe impl Send for SendRunLoop {}
unsafe impl Sync for SendRunLoop {}

/// Wrapper allowing `CFRunLoopSourceInvalidate` to be called safely from another thread on drop.
struct SendRunLoopSource(CFRetained<CFRunLoopSource>);

// SAFETY: CoreFoundation explicitly documents `CFRunLoopSourceInvalidate` as thread-safe.
unsafe impl Send for SendRunLoopSource {}
unsafe impl Sync for SendRunLoopSource {}

struct MonitorStopState {
    run_loop: Mutex<Option<(SendRunLoop, SendRunLoopSource)>>,
    stopped: AtomicBool,
}

/// Global Option/Command release monitor using `CGEventTap`.
///
/// Fails softly when Accessibility / Input Monitoring permission is not granted (logs one
/// warning and exits its thread without panicking or busy-spinning).
struct MacosAltMonitor {
    state: Arc<MonitorStopState>,
    handle: Option<JoinHandle<()>>,
}

impl MacosAltMonitor {
    fn spawn(waker: AppWaker) -> Self {
        let state = Arc::new(MonitorStopState {
            run_loop: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });
        let state_bg = Arc::clone(&state);

        let handle = std::thread::Builder::new()
            .name("macos-mod-tap".into())
            .spawn(move || {
                autoreleasepool(|_| {
                    let ctx_ptr = Box::into_raw(Box::new(TapContext {
                        port_ptr: AtomicUsize::new(0),
                        prev_held: AtomicBool::new(false),
                        waker,
                    }));
                    // Always reclaim `ctx_ptr` after `port` is disabled/invalidated/dropped.
                    let _ctx_guard = TapContextGuard(ctx_ptr);
                    let mask = 1u64 << (CGEventType::FlagsChanged.0 as u64);

                    let tap = unsafe {
                        CGEvent::tap_create(
                            CGEventTapLocation::SessionEventTap,
                            CGEventTapPlacement::HeadInsertEventTap,
                            CGEventTapOptions::ListenOnly,
                            mask,
                            Some(event_tap_callback),
                            ctx_ptr.cast::<c_void>(),
                        )
                    };

                    let Some(port) = tap else {
                        log::warn!(
                            "macOS CGEventTap unavailable (grant Accessibility / Input Monitoring \
                             permission for global Option/Command release detection); \
                             mouse clicks and `qalttab commit`/`cancel` remain active"
                        );
                        return;
                    };

                    // Store the port pointer through the shared raw `TapContext` using atomics
                    // (no `&mut TapContext` exists after `Box::into_raw`).
                    unsafe {
                        (*ctx_ptr)
                            .port_ptr
                            .store((&*port as *const CFMachPort) as usize, Ordering::Release);
                    }

                    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
                        log::warn!("Failed to create CFRunLoopSource for CGEventTap");
                        unsafe {
                            (*ctx_ptr).port_ptr.store(0, Ordering::Release);
                        }
                        CGEvent::tap_enable(&port, false);
                        CFMachPort::invalidate(&port);
                        return;
                    };
                    let Some(rl) = CFRunLoop::current() else {
                        log::warn!("Failed to obtain current CFRunLoop for CGEventTap");
                        unsafe {
                            (*ctx_ptr).port_ptr.store(0, Ordering::Release);
                        }
                        CGEvent::tap_enable(&port, false);
                        CFMachPort::invalidate(&port);
                        return;
                    };

                    let should_run = {
                        let mut slot = state_bg.run_loop.lock().unwrap();
                        if state_bg.stopped.load(Ordering::Acquire) {
                            false
                        } else {
                            unsafe {
                                rl.add_source(Some(&source), kCFRunLoopCommonModes);
                            }
                            CGEvent::tap_enable(&port, true);
                            *slot = Some((SendRunLoop(rl), SendRunLoopSource(source.clone())));
                            true
                        }
                    };

                    if should_run {
                        while !state_bg.stopped.load(Ordering::Acquire) {
                            // Bounded run-loop slice + source invalidation eliminates the race
                            // where `Drop` calls `CFRunLoopStop` before `CFRunLoop::run` enters.
                            let mode = unsafe { kCFRunLoopDefaultMode };
                            CFRunLoop::run_in_mode(mode, 0.1, true);
                        }
                    }

                    *state_bg.run_loop.lock().unwrap() = None;
                    source.invalidate();
                    unsafe {
                        (*ctx_ptr).port_ptr.store(0, Ordering::Release);
                    }
                    CGEvent::tap_enable(&port, false);
                    CFMachPort::invalidate(&port);
                    // Drop `port` before `_ctx_guard` reclaims `ctx_ptr`.
                    drop(port);
                });
            })
            .expect("failed to spawn macos-mod-tap thread");

        Self {
            state,
            handle: Some(handle),
        }
    }
}

impl Drop for MacosAltMonitor {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        if let Some((rl, source)) = self.state.run_loop.lock().unwrap().as_ref() {
            source.0.invalidate();
            rl.0.stop();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

enum MacosEvent {
    Ipc { seq: u64, response: Response },
    MruWake,
    Alt(AltKeyEvent),
}

fn handle_pointer_event(
    ev: WidPointerEvent,
    state: &mut SwitcherState,
    accepts_destructive: impl FnOnce(&HitTarget) -> bool,
) -> Vec<SwitcherAction> {
    match ev {
        WidPointerEvent::Move(wid) => {
            if state.on_hover_wid(wid.as_deref()) {
                vec![SwitcherAction::Redraw]
            } else {
                Vec::new()
            }
        }
        WidPointerEvent::Leave => {
            if state.on_hover_wid(None) {
                vec![SwitcherAction::Redraw]
            } else {
                Vec::new()
            }
        }
        WidPointerEvent::LeftClick(target) => state.on_click_wid(&target.wid),
        WidPointerEvent::MiddleClick(target) => {
            if accepts_destructive(&target) {
                state.on_middle_click_wid(&target.wid)
            } else {
                Vec::new()
            }
        }
    }
}

fn handle_macos_event(
    msg: MacosEvent,
    state: &mut SwitcherState,
    mru: &SharedMruState,
    wake_pending: &AtomicBool,
    now: Instant,
) -> (Vec<SwitcherAction>, Option<Vec<WindowEntry>>) {
    match msg {
        MacosEvent::Ipc { seq, response } => {
            let actions = if matches!(
                response.message_type,
                MessageType::CycleNext | MessageType::CyclePrev
            ) {
                let (rev, snap) = mru.snapshot();
                state.on_ipc_message_with_mru_rev(seq, response, Some((rev, &snap)), now)
            } else {
                state.on_ipc_message_with_mru_rev(seq, response, None, now)
            };
            (actions, None)
        }
        MacosEvent::MruWake => {
            // Clear before reading snapshot so concurrent updates re-arm wakeup.
            wake_pending.store(false, Ordering::Release);
            let (rev, wins) = mru.snapshot();
            let actions = state.on_mru_update_rev(rev, &wins);
            (actions, Some(wins))
        }
        MacosEvent::Alt(AltKeyEvent::Pressed) => {
            state.on_alt_pressed();
            (Vec::new(), None)
        }
        MacosEvent::Alt(AltKeyEvent::Released) => (state.on_alt_released(now), None),
    }
}

/// Run the native macOS AppKit event loop backed by `qtile-rs` JSON IPC and `subscribe`.
pub fn run_macos_ui(
    config: Config,
    ipc: IpcServer,
    qtile_client: QtileRsClient,
    mru: Arc<SharedMruState>,
    backend: Arc<dyn WmBackend>,
) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().context("qalttab macOS UI must run on the main thread")?;
    let wake_queue = Arc::new(WakeBatchQueue::<MacosEvent>::new());
    let (app, mut overlay, mut renderer, waker) = autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let overlay = MacosOverlay::new(mtm);
        let waker = AppWaker::new(&app, Arc::clone(&wake_queue));
        let mut renderer = Renderer::new(config);
        renderer.set_output_bounds(overlay.output_bounds());
        app.finishLaunching();
        (app, overlay, renderer, waker)
    });

    // 1. Background IPC listener thread polling our local Unix control socket.
    let ipc_stop = Arc::new(AtomicBool::new(false));
    let ipc_stop_c = Arc::clone(&ipc_stop);
    let ipc_waker = waker.clone();
    let _ipc_thread = std::thread::Builder::new()
        .name("qalttab-ipc".into())
        .spawn(move || run_ipc_poll_thread(ipc, ipc_waker, ipc_stop_c))
        .expect("failed to spawn qalttab-ipc thread");

    // 2. Background qtile-rs event subscriber (subscribe-first, auto-reconnect, coalesced wakes).
    let wake_pending = Arc::new(AtomicBool::new(false));
    let sub_waker = waker.clone();
    let _subscriber = QtileRsSubscriber::spawn_coalesced(
        qtile_client,
        Arc::clone(&mru),
        Arc::clone(&wake_pending),
        move || {
            sub_waker.post_event(MacosEvent::MruWake);
        },
    );

    // 3. Background CGEventTap Option/Command release monitor (non-fatal if no Accessibility).
    let _alt_monitor = MacosAltMonitor::spawn(waker);

    // 4. Background WM command worker so focus/kill never blocks AppKit.
    let (cmd_tx, cmd_rx) = mpsc::channel::<QtileCommand>();
    let _cmd_thread = std::thread::Builder::new()
        .name("qtile-rs-cmd".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    QtileCommand::CommitSelection {
                        candidate_wids,
                        override_focus,
                    } => backend.commit_selection(&candidate_wids, override_focus),
                    QtileCommand::FocusClicked { wid, fallback_wids } => {
                        backend.focus_clicked(&wid, &fallback_wids)
                    }
                    QtileCommand::CloseWindow { wid } => backend.close_window(&wid),
                    QtileCommand::QueryLiveWids => {}
                }
            }
        })
        .expect("failed to spawn qtile-rs-cmd thread");

    let mut state = SwitcherState::new();

    loop {
        let turn: anyhow::Result<()> = autoreleasepool(|_| {
            let event = unsafe {
                app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&NSDate::distantFuture()),
                    NSDefaultRunLoopMode,
                    true,
                )
            };
            let Some(ev) = event else {
                return Ok(());
            };
            if ev.r#type() == NSEventType::ApplicationDefined
                && ev.subtype().0 == WAKE_EVENT_SUBTYPE
            {
                // Process ONLY the bounded batch paired with this wakeup event so an earlier
                // wakeup cannot drain a later cancel past an intervening queued native click.
                let wake_id = decode_wake_id(ev.data1(), ev.data2());
                for msg in wake_queue.take_batch(wake_id) {
                    let (actions, prewarm_wins) =
                        handle_macos_event(msg, &mut state, &mru, &wake_pending, Instant::now());
                    apply_macos_actions(&actions, &state, &mut renderer, &mut overlay, &cmd_tx)?;
                    if let Some(wins) = prewarm_wins
                        && !state.is_visible
                    {
                        renderer
                            .icons
                            .prewarm(wins.iter().take(16).map(|w| w.class.as_str()), 2);
                    }
                }
                return Ok(());
            }

            app.sendEvent(&ev);

            // Process mouse hover / click / middle-click events resolved from the painted frame.
            for pointer_ev in overlay.drain_pointer_events() {
                let actions = handle_pointer_event(pointer_ev, &mut state, |target| {
                    overlay.accepts_destructive_click(target)
                });
                apply_macos_actions(&actions, &state, &mut renderer, &mut overlay, &cmd_tx)?;
            }
            Ok(())
        });
        turn?;
    }

    #[allow(unreachable_code)]
    {
        let _ = ipc_stop;
        Ok(())
    }
}

fn run_ipc_poll_thread(mut ipc: IpcServer, waker: AppWaker, stop: Arc<AtomicBool>) {
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(8);
    while !stop.load(Ordering::Relaxed) {
        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: ipc.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for fd in ipc.client_fds() {
            pollfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 250) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            log::error!("IPC poll failed: {err}");
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if rc == 0 && !ipc.has_pending_conns() {
            continue;
        }

        let messages = ipc.poll_messages();
        if !messages.is_empty() {
            let batch = messages
                .into_iter()
                .map(|(seq, response)| MacosEvent::Ipc { seq, response })
                .collect();
            waker.post_batch(batch);
        }
    }
}

fn apply_macos_actions(
    actions: &[SwitcherAction],
    state: &SwitcherState,
    renderer: &mut Renderer,
    overlay: &mut MacosOverlay,
    cmd_tx: &Sender<QtileCommand>,
) -> anyhow::Result<()> {
    for action in actions {
        match action {
            SwitcherAction::Redraw => {
                renderer.set_output_bounds(overlay.output_bounds());
                if let Some((plan, pixmap)) =
                    renderer.render(&state.windows, state.focus_index, state.hovered_index)
                {
                    let displayed_cards = plan
                        .cards
                        .into_iter()
                        .filter_map(|card| {
                            state
                                .windows
                                .get(card.window_index)
                                .map(|w| (card, w.id.clone()))
                        })
                        .collect();
                    overlay.present(pixmap, displayed_cards)?;
                }
            }
            SwitcherAction::Hide => {
                overlay.hide();
                renderer.release_surface_memory();
            }
            SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus,
            } => {
                let _ = cmd_tx.send(QtileCommand::CommitSelection {
                    candidate_wids: candidate_wids.clone(),
                    override_focus: *override_focus,
                });
            }
            SwitcherAction::FocusClicked { wid, fallback_wids } => {
                let _ = cmd_tx.send(QtileCommand::FocusClicked {
                    wid: wid.clone(),
                    fallback_wids: fallback_wids.clone(),
                });
            }
            SwitcherAction::CloseWindow { wid } => {
                let _ = cmd_tx.send(QtileCommand::CloseWindow { wid: wid.clone() });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Color;

    #[test]
    fn diff_modifier_flags_detects_press_and_release() {
        assert_eq!(diff_modifier_flags(false, false), None);
        assert_eq!(diff_modifier_flags(false, true), Some(AltKeyEvent::Pressed));
        assert_eq!(diff_modifier_flags(true, true), None);
        assert_eq!(
            diff_modifier_flags(true, false),
            Some(AltKeyEvent::Released)
        );
    }

    #[test]
    fn switcher_modifier_held_matches_option_or_command() {
        assert!(!is_switcher_modifier_held(CGEventFlags::empty()));
        assert!(is_switcher_modifier_held(CGEventFlags::MaskAlternate));
        assert!(is_switcher_modifier_held(CGEventFlags::MaskCommand));
        assert!(!is_switcher_modifier_held(CGEventFlags::MaskShift));
    }

    #[test]
    fn flip_y_maps_bottom_up_to_top_down() {
        assert_eq!(flip_y(200.0, 200.0), 0.0);
        assert_eq!(flip_y(200.0, 0.0), 200.0);
        assert_eq!(flip_y(200.0, 75.5), 124.5);
    }

    #[test]
    fn pixmap_to_cgimage_preserves_dimensions() {
        let mut pm = Pixmap::new(32, 24).unwrap();
        pm.fill(Color::from_rgba8(0x1E, 0x1E, 0x2E, 0xFF));
        let img = pixmap_to_cgimage(&pm).expect("CGImage must be created");
        assert_eq!(CGImage::width(Some(&img)), 32);
        assert_eq!(CGImage::height(Some(&img)), 24);
    }

    #[test]
    fn wake_batch_queue_preserves_native_click_between_earlier_wake_and_later_cancel() {
        use crate::qtile_rs::WindowSnapshot;

        enum SimulatedEvent {
            Wake(isize, isize),
            NativeClick(HitTarget),
        }

        let mru = SharedMruState::new();
        let _ = mru.apply_snapshot(WindowSnapshot {
            windows: vec![
                WindowEntry {
                    id: "10".into(),
                    name: "A".into(),
                    class: "Term".into(),
                    group_name: "1".into(),
                    group_label: "1".into(),
                },
                WindowEntry {
                    id: "20".into(),
                    name: "B".into(),
                    class: "Browser".into(),
                    group_name: "1".into(),
                    group_label: "1".into(),
                },
                WindowEntry {
                    id: "30".into(),
                    name: "C".into(),
                    class: "Editor".into(),
                    group_name: "1".into(),
                    group_label: "1".into(),
                },
            ],
            focused_wid: Some("10".into()),
            group_labels: HashMap::new(),
            sequence: None,
        });

        let queue = WakeBatchQueue::<MacosEvent>::new();
        let wake_pending = AtomicBool::new(false);
        let mut state = SwitcherState::new();
        let now = Instant::now();

        // Queue order in AppKit FIFO: Wake A (open switcher), then native click on window 30,
        // then later Wake B (cancel).
        let id_a = queue
            .push_batch(vec![MacosEvent::Ipc {
                seq: 1,
                response: Response {
                    message_type: MessageType::CycleNext,
                    windows: Vec::new(),
                    focus_index: None,
                },
            }])
            .unwrap();
        let (a1, a2) = encode_wake_id(id_a);
        assert_eq!(decode_wake_id(a1, a2), id_a);

        let id_b = queue
            .push_batch(vec![MacosEvent::Ipc {
                seq: 2,
                response: Response {
                    message_type: MessageType::Cancel,
                    windows: Vec::new(),
                    focus_index: None,
                },
            }])
            .unwrap();
        let (b1, b2) = encode_wake_id(id_b);
        assert_eq!(decode_wake_id(b1, b2), id_b);

        let appkit_fifo = [
            SimulatedEvent::Wake(a1, a2),
            SimulatedEvent::NativeClick(HitTarget {
                wid: "30".into(),
                layout_gen: 1,
            }),
            SimulatedEvent::Wake(b1, b2),
        ];

        let mut click_actions = Vec::new();
        let mut cancel_actions = Vec::new();
        for (step, item) in appkit_fifo.into_iter().enumerate() {
            match item {
                SimulatedEvent::Wake(d1, d2) => {
                    let batch = queue.take_batch(decode_wake_id(d1, d2));
                    let mut step_actions = Vec::new();
                    for msg in batch {
                        let (actions, _) =
                            handle_macos_event(msg, &mut state, &mru, &wake_pending, now);
                        step_actions.extend(actions);
                    }
                    if step == 0 {
                        assert_eq!(step_actions, vec![SwitcherAction::Redraw]);
                        assert!(
                            state.is_visible,
                            "wake A must not drain the later cancel batch past the queued click"
                        );
                    } else {
                        cancel_actions = step_actions;
                    }
                }
                SimulatedEvent::NativeClick(target) => {
                    click_actions = handle_pointer_event(
                        WidPointerEvent::LeftClick(target),
                        &mut state,
                        |_| true,
                    );
                }
            }
        }

        assert!(
            click_actions.iter().any(|a| matches!(
                a,
                SwitcherAction::FocusClicked { wid, .. } if wid == "30"
            )),
            "intervening native click must commit window 30 before later cancel runs: {click_actions:?}"
        );
        assert!(!state.is_visible);
        assert!(
            cancel_actions.is_empty(),
            "later cancel arriving after click hid overlay must be a no-op"
        );
        assert!(queue.take_batch(id_a).is_empty());
        assert!(queue.take_batch(id_b).is_empty());
    }
}
