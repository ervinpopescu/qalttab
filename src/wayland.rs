use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;

use anyhow::{Context, bail};
use tiny_skia::Pixmap;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::render::rgba_to_argb8888;

const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
    Move(f32, f32),
    Leave,
    LeftClick(f32, f32),
    MiddleClick(f32, f32),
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
    _outputs: Vec<wl_output::WlOutput>,
    pub output_size: Option<(u32, u32)>,
    output_scale: u32,

    surface: Option<wl_surface::WlSurface>,
    layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    configured: bool,
    current_size: (u32, u32),
    pending_slot: Option<usize>,

    slots: [Option<ShmSlot>; 2],
    last_pointer: (f32, f32),
    pub pointer_events: Vec<PointerEvent>,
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
            _outputs: Vec::new(),
            output_size: None,
            output_scale: 1,
            surface: None,
            layer_surface: None,
            configured: false,
            current_size: (0, 0),
            pending_slot: None,
            slots: [None, None],
            last_pointer: (0.0, 0.0),
            pointer_events: Vec::new(),
            surface_closed: false,
        }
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
            {
                ptr.release();
            }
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
            }
            _ => {}
        }
    }
}

/// Pure-Rust Wayland overlay client using `zwlr_layer_shell_v1` (Overlay layer) and `wl_shm`.
pub struct WaylandOverlay {
    conn: Connection,
    queue: EventQueue<WaylandState>,
    qh: QueueHandle<WaylandState>,
    pub state: WaylandState,
}

impl WaylandOverlay {
    pub fn connect() -> anyhow::Result<Self> {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
        let mut queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let mut state = WaylandState::new();

        let _registry = conn.display().get_registry(&qh, ());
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
            layer_surface
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            // Initial empty commit triggers compositor Configure.
            surface.commit();

            self.state.surface = Some(surface);
            self.state.layer_surface = Some(layer_surface);
            self.state.configured = false;
            self.state.current_size = (w, h);
            self.state.pending_slot = Some(slot_idx);
            self.state.surface_closed = false;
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
