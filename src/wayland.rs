use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;

use anyhow::{Context, bail};
use tiny_skia::Pixmap;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::render::rgba_to_argb8888;

const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;
pub const KEY_ESC: u32 = 1;
pub const KEY_TAB: u32 = 15;
pub const KEY_LEFTALT: u32 = 56;
pub const KEY_RIGHTALT: u32 = 100;
pub const MOD_SHIFT: u32 = 1 << 0;
pub const MOD_ALT: u32 = 1 << 3;
const MAX_KEYMAP_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
    Move(f32, f32),
    Leave,
    LeftClick(f32, f32),
    MiddleClick(f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Escape,
    TabNext,
    TabPrev,
    AltReleased,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeymap {
    pub escape_keycodes: Vec<u32>,
    pub tab_keycodes: Vec<u32>,
    pub iso_left_tab_keycodes: Vec<u32>,
    pub alt_keycodes: Vec<u32>,
}

impl ParsedKeymap {
    pub fn defaults() -> Self {
        Self {
            escape_keycodes: vec![KEY_ESC],
            tab_keycodes: vec![KEY_TAB],
            iso_left_tab_keycodes: Vec::new(),
            alt_keycodes: vec![KEY_LEFTALT, KEY_RIGHTALT],
        }
    }
}

struct ShmSlot {
    _fd: OwnedFd,
    ptr: NonNull<u8>,
    len: usize,
    width: u32,
    height: u32,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    in_use: bool,
}

impl ShmSlot {
    fn create(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        slot_index: usize,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        let stride = width.checked_mul(4).context("SHM stride overflow")?;
        let len = (stride as usize)
            .checked_mul(height as usize)
            .context("SHM size overflow")?;
        let alloc_len = len.max(4);

        let name = CString::new("qalttab-shm").expect("static cstr");
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error()).context("memfd_create failed");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), alloc_len as libc::off_t) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("ftruncate failed");
        }

        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                alloc_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap failed");
        }
        let ptr = NonNull::new(mapped.cast::<u8>()).context("mmap returned null")?;

        let pool = shm.create_pool(fd.as_fd(), alloc_len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            slot_index,
        );

        Ok(Self {
            _fd: fd,
            ptr,
            len: alloc_len,
            width,
            height,
            pool,
            buffer,
            in_use: false,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

pub struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap: ParsedKeymap,
    keyboard_focused: bool,
    shift_held: bool,
    alt_held_on_surface: bool,
    _outputs: Vec<wl_output::WlOutput>,
    pub output_size: Option<(u32, u32)>,
    output_scale: u32,
    ftl_global: Option<(u32, u32)>,
    ftl_manager: Option<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1>,
    ftl_handles: Vec<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1>,
    pub toplevel_closed: bool,

    surface: Option<wl_surface::WlSurface>,
    layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    configured: bool,
    current_size: (u32, u32),
    pending_slot: Option<usize>,

    slots: [Option<ShmSlot>; 2],
    last_pointer: (f32, f32),
    pub pointer_events: Vec<PointerEvent>,
    pub key_events: Vec<KeyEvent>,
    pub surface_closed: bool,
}

impl WaylandState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            seat: None,
            pointer: None,
            keyboard: None,
            keymap: ParsedKeymap::defaults(),
            keyboard_focused: false,
            shift_held: false,
            alt_held_on_surface: false,
            _outputs: Vec::new(),
            output_size: None,
            output_scale: 1,
            ftl_global: None,
            ftl_manager: None,
            ftl_handles: Vec::new(),
            toplevel_closed: false,
            surface: None,
            layer_surface: None,
            configured: false,
            current_size: (0, 0),
            pending_slot: None,
            slots: [None, None],
            last_pointer: (0.0, 0.0),
            pointer_events: Vec::new(),
            key_events: Vec::new(),
            surface_closed: false,
        }
    }

    pub fn apply_keymap_str(&mut self, keymap: &str) {
        self.keymap = parse_xkb_keymap(keymap).unwrap_or_else(ParsedKeymap::defaults);
        // Disarm pending Mod1 state across a keymap swap (e.g. a second virtual
        // keyboard sending Keymap + Modifiers(0) while physical/VNC Alt is still held).
        self.alt_held_on_surface = false;
        self.shift_held = false;
    }

    pub fn handle_key_press(&mut self, key: u32) {
        if !self.keyboard_focused {
            return;
        }
        if self.keymap.escape_keycodes.contains(&key) {
            self.key_events.push(KeyEvent::Escape);
        } else if self.keymap.iso_left_tab_keycodes.contains(&key) {
            self.key_events.push(KeyEvent::TabPrev);
        } else if self.keymap.tab_keycodes.contains(&key) {
            self.key_events.push(if self.shift_held {
                KeyEvent::TabPrev
            } else {
                KeyEvent::TabNext
            });
        }
    }

    pub fn handle_key_release(&mut self, key: u32) {
        if self.keyboard_focused && self.keymap.alt_keycodes.contains(&key) {
            self.alt_held_on_surface = false;
            self.key_events.push(KeyEvent::AltReleased);
        }
    }

    pub fn handle_modifiers(&mut self, mods_depressed: u32) {
        if !self.keyboard_focused {
            return;
        }
        self.shift_held = (mods_depressed & MOD_SHIFT) != 0;
        let alt_now = (mods_depressed & MOD_ALT) != 0;
        if self.alt_held_on_surface && !alt_now {
            self.key_events.push(KeyEvent::AltReleased);
        }
        self.alt_held_on_surface = alt_now;
    }

    fn commit_slot(&mut self, slot_idx: usize) {
        let Some(ref surface) = self.surface else {
            return;
        };
        let Some(ref mut slot) = self.slots[slot_idx] else {
            return;
        };
        surface.attach(Some(&slot.buffer), 0, 0);
        surface.damage_buffer(0, 0, slot.width as i32, slot.height as i32);
        surface.commit();
        slot.in_use = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "wl_output" => {
                    state
                        ._outputs
                        .push(registry.bind(name, version.min(4), qh, ()));
                }
                "zwlr_foreign_toplevel_manager_v1" if state.ftl_global.is_none() => {
                    // Defer binding until the overlay opens so idle wake-ups stay at zero.
                    state.ftl_global = Some((name, version.min(3)));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot_index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(ref mut slot) = state.slots[*slot_index]
        {
            slot.in_use = false;
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) && width > 0 && height > 0 => {
                let scale = state.output_scale.max(1);
                state.output_size = Some(((width as u32) / scale, (height as u32) / scale));
            }
            wl_output::Event::Scale { factor } if factor > 0 => {
                let new_scale = factor as u32;
                if let Some((w, h)) = state.output_size {
                    let old_scale = state.output_scale.max(1);
                    state.output_size =
                        Some(((w * old_scale) / new_scale, (h * old_scale) / new_scale));
                }
                state.output_scale = new_scale;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            } else if !caps.contains(wl_seat::Capability::Pointer)
                && let Some(ptr) = state.pointer.take()
                && ptr.version() >= 3
            {
                ptr.release();
            }

            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !caps.contains(wl_seat::Capability::Keyboard)
                && let Some(kbd) = state.keyboard.take()
                && kbd.version() >= 3
            {
                kbd.release();
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let len = size as usize;
                let mut parsed_ok = false;
                if len > 0 && len <= MAX_KEYMAP_BYTES {
                    // Wayland v7+ requires MAP_PRIVATE for wl_keyboard keymap fds.
                    let mapped = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            len,
                            libc::PROT_READ,
                            libc::MAP_PRIVATE,
                            fd.as_raw_fd(),
                            0,
                        )
                    };
                    if mapped != libc::MAP_FAILED {
                        let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), len) };
                        let text_bytes = match bytes.iter().position(|&b| b == 0) {
                            Some(nul) => &bytes[..nul],
                            None => bytes,
                        };
                        if let Ok(keymap) = std::str::from_utf8(text_bytes) {
                            state.apply_keymap_str(keymap);
                            parsed_ok = true;
                        }
                        unsafe {
                            libc::munmap(mapped, len);
                        }
                    }
                }
                if !parsed_ok {
                    state.keymap = ParsedKeymap::defaults();
                    state.alt_held_on_surface = false;
                    state.shift_held = false;
                }
            }
            wl_keyboard::Event::Keymap { .. } => {
                state.keymap = ParsedKeymap::defaults();
                state.alt_held_on_surface = false;
                state.shift_held = false;
            }
            wl_keyboard::Event::Enter { .. } => {
                // Ignore Enter.keys (keys already held when the overlay maps, such as
                // Tab press #1) so single-tap Alt+Tab never double-steps.
                state.keyboard_focused = true;
                state.shift_held = false;
                state.alt_held_on_surface = false;
            }
            wl_keyboard::Event::Leave { .. } => {
                state.keyboard_focused = false;
                state.shift_held = false;
                state.alt_held_on_surface = false;
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                state.handle_modifiers(mods_depressed);
            }
            wl_keyboard::Event::Key {
                key,
                state:
                    WEnum::Value(wl_keyboard::KeyState::Pressed | wl_keyboard::KeyState::Repeated),
                ..
            } => {
                state.handle_key_press(key);
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Released),
                ..
            } => {
                state.handle_key_release(key);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let (x, y) = (surface_x as f32, surface_y as f32);
                state.last_pointer = (x, y);
                state.pointer_events.push(PointerEvent::Move(x, y));
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_events.push(PointerEvent::Leave);
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                let (x, y) = state.last_pointer;
                if button == BTN_LEFT {
                    state.pointer_events.push(PointerEvent::LeftClick(x, y));
                } else if button == BTN_MIDDLE {
                    state.pointer_events.push(PointerEvent::MiddleClick(x, y));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer_surface.ack_configure(serial);
                state.configured = true;
                if let Some(slot_idx) = state.pending_slot.take() {
                    state.commit_slot(slot_idx);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.surface_closed = true;
                state.configured = false;
                state.pending_slot = None;
                state.layer_surface = None;
                state.surface = None;
                state.slots = [None, None];
                state.keyboard_focused = false;
                state.shift_held = false;
                state.alt_held_on_surface = false;
                state.key_events.clear();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                state.ftl_handles.push(toplevel);
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                for handle in state.ftl_handles.drain(..) {
                    handle.destroy();
                }
                state.ftl_manager = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        handle: &zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_handle_v1::Event::Closed = event {
            let id = handle.id();
            state.ftl_handles.retain(|h| h.id() != id);
            handle.destroy();
            state.toplevel_closed = true;
        }
    }
}

/// Pure-Rust Wayland overlay client using `zwlr_layer_shell_v1` (Overlay layer) and `wl_shm`.
pub struct WaylandOverlay {
    conn: Connection,
    queue: EventQueue<WaylandState>,
    qh: QueueHandle<WaylandState>,
    registry: wl_registry::WlRegistry,
    pub state: WaylandState,
}

impl WaylandOverlay {
    pub fn connect() -> anyhow::Result<Self> {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
        let mut queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let mut state = WaylandState::new();

        let registry = conn.display().get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .context("Wayland initial registry roundtrip failed")?;

        if state.compositor.is_none() {
            bail!("Wayland compositor does not advertise wl_compositor");
        }
        if state.shm.is_none() {
            bail!("Wayland compositor does not advertise wl_shm");
        }
        if state.layer_shell.is_none() {
            bail!("Wayland compositor does not advertise zwlr_layer_shell_v1");
        }

        // Second roundtrip completes wl_seat capabilities -> wl_pointer binding.
        let _ = queue.roundtrip(&mut state);

        Ok(Self {
            conn,
            queue,
            qh,
            registry,
            state,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    pub fn flush(&self) -> anyhow::Result<()> {
        self.conn.flush().context("Wayland flush failed")
    }

    pub fn dispatch_pending(&mut self) -> anyhow::Result<()> {
        self.queue
            .dispatch_pending(&mut self.state)
            .context("Wayland dispatch_pending failed")?;
        Ok(())
    }

    pub fn prepare_read(
        &mut self,
    ) -> anyhow::Result<Option<wayland_client::backend::ReadEventsGuard>> {
        self.dispatch_pending()?;
        self.flush()?;
        Ok(self.conn.prepare_read())
    }

    /// Present `pixmap` on the centered Overlay layer surface.
    ///
    /// On first show, creates the layer surface (assigned to the compositor's active
    /// output automatically) and commits the buffer immediately upon `Configure`.
    /// On subsequent updates while visible, attaches and commits with zero roundtrips.
    pub fn present(&mut self, pixmap: &Pixmap) -> anyhow::Result<()> {
        let w = pixmap.width();
        let h = pixmap.height();

        let slot_idx = self.acquire_slot(w, h)?;
        if let Some(ref mut slot) = self.state.slots[slot_idx] {
            rgba_to_argb8888(
                pixmap.data(),
                &mut slot.as_mut_slice()[..pixmap.data().len()],
            );
        }

        if self.state.surface.is_none() {
            let compositor = self
                .state
                .compositor
                .as_ref()
                .context("wl_compositor missing")?;
            let layer_shell = self
                .state
                .layer_shell
                .as_ref()
                .context("zwlr_layer_shell_v1 missing")?;

            let surface = compositor.create_surface(&self.qh, ());
            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                None, // Compositor places on currently focused output
                zwlr_layer_shell_v1::Layer::Overlay,
                "qalttab".into(),
                &self.qh,
                (),
            );
            layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::empty());
            layer_surface.set_size(w, h);
            layer_surface.set_exclusive_zone(0);
            layer_surface.set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            );
            // Initial empty commit triggers compositor Configure.
            surface.commit();

            self.state.surface = Some(surface);
            self.state.layer_surface = Some(layer_surface);
            self.state.configured = false;
            self.state.current_size = (w, h);
            self.state.pending_slot = Some(slot_idx);
            self.state.keyboard_focused = false;
            self.state.shift_held = false;
            self.state.alt_held_on_surface = false;
            self.state.key_events.clear();
            self.state.surface_closed = false;
            self.state.toplevel_closed = false;

            // Subscribe to toplevel close events only while the overlay is open.
            if self.state.ftl_manager.is_none()
                && let Some((name, version)) = self.state.ftl_global
            {
                self.state.ftl_manager = Some(self.registry.bind(name, version, &self.qh, ()));
            }

            self.flush()?;
            return Ok(());
        }

        if self.state.current_size != (w, h) {
            if let Some(ref layer_surface) = self.state.layer_surface {
                layer_surface.set_size(w, h);
            }
            self.state.current_size = (w, h);
        }

        if self.state.configured {
            self.state.commit_slot(slot_idx);
        } else {
            self.state.pending_slot = Some(slot_idx);
        }
        self.flush()?;
        Ok(())
    }

    /// Unmap and destroy the overlay surface and release SHM buffers to return idle RSS to ~0.
    pub fn hide(&mut self) -> anyhow::Result<()> {
        if let Some(surface) = self.state.surface.take() {
            surface.attach(None, 0, 0);
            surface.commit();
            if let Some(layer_surface) = self.state.layer_surface.take() {
                layer_surface.destroy();
            }
            surface.destroy();
        }
        if let Some(mgr) = self.state.ftl_manager.take() {
            mgr.stop();
        }
        for handle in self.state.ftl_handles.drain(..) {
            handle.destroy();
        }
        self.state.keyboard_focused = false;
        self.state.shift_held = false;
        self.state.alt_held_on_surface = false;
        self.state.key_events.clear();
        self.state.toplevel_closed = false;
        self.state.configured = false;
        self.state.current_size = (0, 0);
        self.state.pending_slot = None;
        self.state.slots = [None, None];
        self.flush()?;
        Ok(())
    }

    fn acquire_slot(&mut self, w: u32, h: u32) -> anyhow::Result<usize> {
        let shm = self.state.shm.as_ref().context("wl_shm missing")?;

        // Prefer a free slot already matching `(w, h)`.
        for (i, slot) in self.state.slots.iter().enumerate() {
            if let Some(s) = slot
                && !s.in_use
                && s.width == w
                && s.height == h
            {
                return Ok(i);
            }
        }

        // Otherwise pick any free slot (or slot 0 if both busy) and allocate exact size.
        let idx = self
            .state
            .slots
            .iter()
            .position(|s| s.as_ref().is_none_or(|b| !b.in_use))
            .unwrap_or(0);
        self.state.slots[idx] = Some(ShmSlot::create(shm, &self.qh, idx, w, h)?);
        Ok(idx)
    }
}

/// Parse Linux evdev keycodes for `Escape`, `Tab`, and `ISO_Left_Tab` from an XKB v1 keymap.
///
/// Returns `None` only when `keymap` is not a valid XKB v1 keymap (no keycode definitions or
/// missing `xkb_symbols`). A valid minimal keymap (such as one synthesized by `wtype`) with no
/// `Escape` or `Tab` bindings returns `Some` with empty vectors so callers do not fall back to
/// evdev `KEY_ESC` (1) and falsely cancel on an unrelated virtual key.
pub fn parse_xkb_keymap(keymap: &str) -> Option<ParsedKeymap> {
    let mut name_to_evdev: HashMap<&str, u32> = HashMap::new();
    for raw_line in keymap.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if !line.starts_with('<') {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let name = lhs.trim();
        if !name.starts_with('<') || !name.ends_with('>') {
            continue;
        }
        let num_str = rhs.trim().trim_end_matches(';').trim();
        if let Ok(xkb_code) = num_str.parse::<u32>()
            && xkb_code >= 8
        {
            name_to_evdev.insert(name, xkb_code - 8);
        }
    }

    if name_to_evdev.is_empty() || !keymap.contains("xkb_symbols") {
        return None;
    }

    let mut escape_keycodes = Vec::new();
    let mut tab_keycodes = Vec::new();
    let mut iso_left_tab_keycodes = Vec::new();
    let mut alt_keycodes = Vec::new();
    let bytes = keymap.as_bytes();
    let mut pos = 0;
    while let Some(rel) = keymap[pos..].find("key ") {
        let start = pos + rel;
        let boundary_ok =
            start == 0 || matches!(bytes[start - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'{');
        pos = start + 4;
        if !boundary_ok {
            continue;
        }

        let rest = keymap[pos..].trim_start();
        if !rest.starts_with('<') {
            continue;
        }
        let Some(gt) = rest.find('>') else {
            continue;
        };
        let key_name = &rest[..=gt];
        let after_name = &rest[gt + 1..];
        let Some(open_brace) = after_name.find('{') else {
            continue;
        };
        let inside = &after_name[open_brace + 1..];
        let Some(close_brace) = inside.find('}') else {
            continue;
        };
        let body = &inside[..close_brace];
        let mut bracket_pos = 0;
        while let Some(rel_open) = body[bracket_pos..].find('[') {
            let open_br = bracket_pos + rel_open;
            let Some(rel_close) = body[open_br + 1..].find(']') else {
                break;
            };
            let close_br = open_br + 1 + rel_close;
            let syms = &body[open_br + 1..close_br];
            let first_sym = syms.split(',').next().unwrap_or("").trim();
            if let Some(&evdev) = name_to_evdev.get(key_name) {
                if first_sym == "Escape" || first_sym.eq_ignore_ascii_case("0xff1b") {
                    if !escape_keycodes.contains(&evdev) {
                        escape_keycodes.push(evdev);
                    }
                    break;
                }
                if first_sym == "Tab" || first_sym.eq_ignore_ascii_case("0xff09") {
                    if !tab_keycodes.contains(&evdev) {
                        tab_keycodes.push(evdev);
                    }
                    break;
                }
                if first_sym == "ISO_Left_Tab" || first_sym.eq_ignore_ascii_case("0xfe20") {
                    if !iso_left_tab_keycodes.contains(&evdev) {
                        iso_left_tab_keycodes.push(evdev);
                    }
                    break;
                }
                if first_sym == "Alt_L"
                    || first_sym == "Alt_R"
                    || first_sym.eq_ignore_ascii_case("0xffe9")
                    || first_sym.eq_ignore_ascii_case("0xffea")
                {
                    if !alt_keycodes.contains(&evdev) {
                        alt_keycodes.push(evdev);
                    }
                    break;
                }
            }
            bracket_pos = close_br + 1;
        }
    }

    Some(ParsedKeymap {
        escape_keycodes,
        tab_keycodes,
        iso_left_tab_keycodes,
        alt_keycodes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xkb_parser_extracts_standard_remapped_escape_and_tab_keycodes() {
        let keymap = r#"
xkb_keymap {
    xkb_keycodes "evdev" {
        <ESC> = 9;
        <TAB> = 23;
        <CAPS> = 66;
        alias <FOO> = <ESC>;
    };
    xkb_symbols "pc+us" {
        key <ESC>  { [ Escape ] };
        key <TAB>  { [ Tab, ISO_Left_Tab ] };
        key <CAPS> {
            type = "ONE_LEVEL",
            symbols[Group1]= [ Escape ]
        };
    };
};
"#;
        let parsed = parse_xkb_keymap(keymap).expect("valid keymap");
        assert_eq!(parsed.escape_keycodes, vec![1, 58]);
        assert_eq!(parsed.tab_keycodes, vec![15]);
        assert!(parsed.iso_left_tab_keycodes.is_empty());
    }

    #[test]
    fn xkb_parser_extracts_wtype_and_xkbcommon_hex_keycodes() {
        let keymap = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 255;
    <K1> = 9;
    <K2> = 10;
    <K3> = 11;
    <K4> = 12;
    <I225> = 233;
};
xkb_symbols "(unnamed)" {
    key <K1> { type= "ONE_LEVEL", symbols[1]= [ 0xffe9 ] };
    key <K2> { type= "ONE_LEVEL", symbols[1]= [ 0xff09 ] };
    key <K3> { type= "ONE_LEVEL", symbols[1]= [ 0xff1b ] };
    key <K4> { type= "ONE_LEVEL", symbols[1]= [ 0xfe20 ] };
    key <I225> { [ 0x1008ff1b ] };
};
};"#;
        let parsed = parse_xkb_keymap(keymap).expect("valid keymap");
        assert_eq!(parsed.escape_keycodes, vec![3]);
        assert_eq!(parsed.tab_keycodes, vec![2]);
        assert_eq!(parsed.iso_left_tab_keycodes, vec![4]);
        assert_eq!(parsed.alt_keycodes, vec![1]);
    }

    #[test]
    fn minimal_keymap_without_escape_does_not_false_cancel_on_keycode_1() {
        let minimal_a_and_tab = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 12;
    <K1> = 9;
    <K2> = 10;
};
xkb_symbols "(unnamed)" {
    key <K1> { [ a ] };
    key <K2> { [ Tab ] };
};
};"#;
        let mut st = WaylandState::new();
        st.keyboard_focused = true;
        st.apply_keymap_str(minimal_a_and_tab);
        assert!(st.keymap.escape_keycodes.is_empty());
        assert_eq!(st.keymap.tab_keycodes, vec![2]);

        // Keycode 1 maps to 'a' (not Escape) -> must emit zero events!
        st.handle_key_press(1);
        assert!(
            st.key_events.is_empty(),
            "keycode 1 on minimal keymap without Escape must not cancel: {:?}",
            st.key_events
        );

        // Keycode 2 maps to Tab -> forward without Shift, backward with Shift.
        st.handle_key_press(2);
        st.handle_modifiers(MOD_SHIFT | MOD_ALT);
        st.handle_key_press(2);
        assert_eq!(st.key_events, vec![KeyEvent::TabNext, KeyEvent::TabPrev]);
    }

    #[test]
    fn invalid_keymap_falls_back_to_evdev_defaults() {
        let mut st = WaylandState::new();
        st.keyboard_focused = true;
        st.apply_keymap_str("not a valid xkb keymap");
        assert_eq!(st.keymap, ParsedKeymap::defaults());

        st.handle_key_press(KEY_ESC);
        st.handle_key_press(KEY_TAB);
        assert_eq!(st.key_events, vec![KeyEvent::Escape, KeyEvent::TabNext]);
    }

    #[test]
    fn keymap_swap_while_alt_held_disarms_mod1_release_without_early_commit() {
        let minimal_a = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 12;
    <K1> = 9;
};
xkb_symbols "(unnamed)" {
    key <K1> { [ a ] };
};
};"#;
        let mut st = WaylandState::new();
        st.keyboard_focused = true;
        // Physical/VNC keyboard holds Mod1 on the current keymap.
        st.handle_modifiers(MOD_ALT);

        // Second virtual keyboard (e.g., wtype) swaps in a new Keymap + Modifiers(0).
        st.apply_keymap_str(minimal_a);
        st.handle_modifiers(0);
        assert!(
            st.key_events.is_empty(),
            "Modifiers(0) after Keymap swap must not emit AltReleased: {:?}",
            st.key_events
        );

        // Same-keymap Mod1 pressed -> released still emits AltReleased.
        st.handle_modifiers(MOD_ALT);
        st.handle_modifiers(0);
        assert_eq!(st.key_events, vec![KeyEvent::AltReleased]);
    }

    #[test]
    fn alt_key_release_emits_single_alt_released_even_with_followup_modifiers() {
        let mut st = WaylandState::new();
        st.keyboard_focused = true;
        st.handle_modifiers(MOD_ALT);
        st.handle_key_release(KEY_LEFTALT);
        st.handle_modifiers(0);
        assert_eq!(st.key_events, vec![KeyEvent::AltReleased]);
    }
}
