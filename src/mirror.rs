//! Host-window mirror: exposes each internal toplevel as a real xdg_toplevel on the
//! user's desktop compositor, with our own titlebar, input forwarding, and a text-only
//! clipboard bridge.
//!
//! This module is a Wayland *client* of the host compositor. It keeps its own
//! connection/event queue and is pumped from `Agent::tick`, so the daemon stays
//! single-threaded and no second process is needed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::delegate_noop;
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::Agent;

const BAR_H: i32 = 28;
const CLOSE_W: i32 = 40;
const TEXT_MIMES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];
const HOST_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

enum ClipMsg {
    Host { gen: u64, text: String },
    Internal { gen: u64, text: String },
}

enum HostEvent {
    Focus(u32),
    PointerMotion {
        id: u32,
        x: f64,
        y: f64,
    },
    PointerButton {
        id: u32,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
        serial: u32,
    },
    PointerAxis {
        id: u32,
        x: f64,
        y: f64,
        dy: f64,
    },
    Key {
        id: u32,
        code: u32,
        pressed: bool,
    },
    Close(u32),
}

struct OfferInfo {
    mime_types: Vec<String>,
}

/// User data attached to a host `wl_data_source` we created.
struct SourceData {
    text: String,
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    _file: File,
    ptr: *mut u8,
    len: usize,
    width: i32,
    height: i32,
    stride: i32,
    busy: bool,
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
        self.buffer.destroy();
    }
}

struct HostWindow {
    internal_id: u32,
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    buffers: Vec<ShmBuffer>,
    content_w: i32,
    content_h: i32,
    /// 28 with our client-side titlebar, 0 if the host insists on server-side decorations.
    bar_h: i32,
    size_dirty: bool,
    title: String,
    content_seq_seen: u64,
    configured: bool,
    pending_configure: Vec<u32>,
    dirty: bool,
    pointer_pos: (f64, f64),
    pointer_grabbed: bool,
}

struct Snap {
    id: u32,
    title: String,
    w: i32,
    h: i32,
    seq: u64,
}

struct HostState {
    _globals: GlobalList,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    wm_base: xdg_wm_base::XdgWmBase,
    decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    seat: wl_seat::WlSeat,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    data_device_manager: wl_data_device_manager::WlDataDeviceManager,
    data_device: wl_data_device::WlDataDevice,
    windows: Vec<HostWindow>,
    offers: HashMap<ObjectId, OfferInfo>,
    selection_offer: Option<wl_data_offer::WlDataOffer>,
    current_source: Option<wl_data_source::WlDataSource>,
    events: Vec<HostEvent>,
    last_serial: u32,
    keyboard_focus: Option<u32>,
    pointer_focus: Option<u32>,
    pressed_keys: HashSet<u32>,
    clip_tx: Sender<ClipMsg>,
    host_gen: u64,
    internal_gen: u64,
    recent_internal_texts: VecDeque<String>,
    last_host_text: Option<String>,
    retired_buffers: Vec<ShmBuffer>,
}

pub struct Mirror {
    conn: Connection,
    queue: EventQueue<HostState>,
    qh: QueueHandle<HostState>,
    state: HostState,
    rx: Receiver<ClipMsg>,
    dead: bool,
}

fn pick_mime(mimes: &[String]) -> Option<String> {
    for want in TEXT_MIMES {
        if let Some(m) = mimes.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return Some(m.clone());
        }
    }
    None
}

fn make_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        eprintln!(
            "[mirror] pipe2 failed: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    unsafe {
        Some((
            OwnedFd::from_raw_fd(fds[0]),
            OwnedFd::from_raw_fd(fds[1]),
        ))
    }
}

fn spawn_reader<F>(read_fd: OwnedFd, tx: Sender<ClipMsg>, mk: F)
where
    F: FnOnce(String) -> ClipMsg + Send + 'static,
{
    let mut f = File::from(read_fd);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).into_owned();
        let _ = tx.send(mk(text));
    });
}

fn create_shm_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<HostState>,
    width: i32,
    height: i32,
) -> Result<ShmBuffer, String> {
    if width <= 0 || height <= 0 {
        return Err(format!("invalid buffer size {width}x{height}"));
    }
    let stride = width * 4;
    let size = stride as usize * height as usize;
    let name = CString::new("agentc-mirror").unwrap();
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(format!(
            "memfd_create: {}",
            std::io::Error::last_os_error()
        ));
    }
    let file = unsafe { File::from_raw_fd(raw) };
    if unsafe { libc::ftruncate(file.as_raw_fd(), size as libc::off_t) } != 0 {
        return Err(format!(
            "ftruncate: {}",
            std::io::Error::last_os_error()
        ));
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(format!("mmap: {}", std::io::Error::last_os_error()));
    }
    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        stride,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(ShmBuffer {
        buffer,
        _file: file,
        ptr: ptr as *mut u8,
        len: size,
        width,
        height,
        stride,
        busy: false,
    })
}

fn draw_titlebar(buf: &ShmBuffer, w: i32, h: i32, bar_h: i32, title: &str) {
    use cairo::{Context, FontSlant, FontWeight, Format, ImageSurface};
    let surface = match unsafe {
        ImageSurface::create_for_data_unsafe(
            buf.ptr,
            Format::ARgb32,
            w,
            h,
            buf.stride,
        )
    } {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[mirror] cairo surface: {e}");
            return;
        }
    };
    let cr = match Context::new(&surface) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[mirror] cairo context: {e}");
            return;
        }
    };
    // Titlebar background
    cr.set_source_rgb(0.16, 0.17, 0.19);
    cr.rectangle(0.0, 0.0, w as f64, bar_h as f64);
    let _ = cr.fill();
    // Bottom separator
    cr.set_source_rgb(0.08, 0.09, 0.10);
    cr.rectangle(0.0, (bar_h - 1) as f64, w as f64, 1.0);
    let _ = cr.fill();
    // Title text, clipped so it never overlaps the close button
    let _ = cr.save();
    cr.rectangle(0.0, 0.0, (w - CLOSE_W) as f64, bar_h as f64);
    cr.clip();
    cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Normal);
    cr.set_font_size(13.0);
    cr.set_source_rgb(0.90, 0.91, 0.93);
    cr.move_to(12.0, (bar_h as f64 * 0.5) + 4.5);
    let _ = cr.show_text(title);
    let _ = cr.restore();
    // Close button: draw an X instead of depending on a font glyph
    let cx = w as f64 - (CLOSE_W as f64 / 2.0);
    let cy = bar_h as f64 / 2.0;
    cr.set_source_rgb(0.78, 0.80, 0.84);
    cr.set_line_width(1.5);
    cr.move_to(cx - 4.0, cy - 4.0);
    cr.line_to(cx + 4.0, cy + 4.0);
    cr.move_to(cx + 4.0, cy - 4.0);
    cr.line_to(cx - 4.0, cy + 4.0);
    let _ = cr.stroke();
    surface.flush();
}

fn host_title(title: &str, id: u32) -> String {
    if title.is_empty() {
        format!("agentc — window #{id}")
    } else {
        title.to_string()
    }
}

fn resize_host_window(hw: &mut HostWindow, retired: &mut Vec<ShmBuffer>) {
    let total_w = hw.content_w;
    let total_h = hw.content_h + hw.bar_h;
    hw.toplevel.set_min_size(total_w, total_h);
    hw.toplevel.set_max_size(total_w, total_h);
    hw.xdg_surface.set_window_geometry(0, 0, total_w, total_h);
    let mut keep = Vec::new();
    for b in hw.buffers.drain(..) {
        if b.width == total_w && b.height == total_h {
            keep.push(b);
        } else if b.busy {
            retired.push(b);
        } else {
            drop(b);
        }
    }
    hw.buffers = keep;
    hw.size_dirty = false;
}

impl HostState {
    fn window_index(&self, id: u32) -> Option<usize> {
        self.windows.iter().position(|w| w.internal_id == id)
    }

    fn window_id_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<u32> {
        let oid = surface.id();
        self.windows
            .iter()
            .find(|w| w.surface.id() == oid)
            .map(|w| w.internal_id)
    }
}

impl Mirror {
    pub fn new(host_display: &str) -> Result<Self, String> {
        let path = if host_display.contains('/') {
            PathBuf::from(host_display)
        } else {
            let rt = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
            rt.join(host_display)
        };
        let stream = UnixStream::connect(&path)
            .map_err(|e| format!("connect {}: {e}", path.display()))?;
        let conn = Connection::from_socket(stream)
            .map_err(|e| format!("wayland connection: {e}"))?;
        let (globals, queue) = registry_queue_init::<HostState>(&conn)
            .map_err(|e| format!("wayland registry: {e}"))?;
        let qh = queue.handle();

        let compositor: wl_compositor::WlCompositor = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| format!("wl_compositor: {e}"))?;
        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("wl_shm: {e}"))?;
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=7, ())
            .map_err(|e| format!("wl_seat: {e}"))?;
        let wm_base: xdg_wm_base::XdgWmBase = globals
            .bind(&qh, 1..=3, ())
            .map_err(|e| format!("xdg_wm_base: {e}"))?;
        let data_device_manager: wl_data_device_manager::WlDataDeviceManager = globals
            .bind(&qh, 1..=3, ())
            .map_err(|e| format!("wl_data_device_manager: {e}"))?;
        let decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1> =
            globals.bind(&qh, 1..=2, ()).ok();
        let data_device = data_device_manager.get_data_device(&seat, &qh, ());
        let (tx, rx) = mpsc::channel();

        let state = HostState {
            _globals: globals,
            compositor,
            shm,
            wm_base,
            decoration_manager,
            seat,
            pointer: None,
            keyboard: None,
            data_device_manager,
            data_device,
            windows: Vec::new(),
            offers: HashMap::new(),
            selection_offer: None,
            current_source: None,
            events: Vec::new(),
            last_serial: 0,
            keyboard_focus: None,
            pointer_focus: None,
            pressed_keys: HashSet::new(),
            clip_tx: tx,
            host_gen: 0,
            internal_gen: 0,
            recent_internal_texts: VecDeque::new(),
            last_host_text: None,
            retired_buffers: Vec::new(),
        };
        let mut mirror = Mirror {
            conn,
            queue,
            qh,
            state,
            rx,
            dead: false,
        };
        mirror
            .queue
            .roundtrip(&mut mirror.state)
            .map_err(|e| format!("wayland roundtrip: {e}"))?;
        let _ = mirror.conn.flush();
        Ok(mirror)
    }

    /// Pump host events, sync windows, and forward input/clipboard. Called once per tick.
    pub fn pump(&mut self, agent: &mut Agent) {
        if self.dead {
            return;
        }
        if let Some(guard) = self.conn.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => {
                    eprintln!("[mirror] host connection lost: {e:?}");
                    self.dead = true;
                    return;
                }
            }
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            eprintln!("[mirror] host dispatch failed: {e:?}");
            self.dead = true;
            return;
        }

        self.sync_internal_selection(agent);

        while let Ok(msg) = self.rx.try_recv() {
            self.apply_clip(agent, msg);
        }

        let events = std::mem::take(&mut self.state.events);
        self.apply_host_events(agent, events);

        self.sync_windows(agent);
        self.paint_dirty(agent);

        if let Err(e) = self.conn.flush() {
            match &e {
                WaylandError::Io(io) if io.kind() == ErrorKind::WouldBlock => {}
                _ => {
                    eprintln!("[mirror] host flush failed: {e:?}");
                    self.dead = true;
                }
            }
        }
    }

    fn sync_internal_selection(&mut self, agent: &mut Agent) {
        let Some(pending) = agent.pending_internal_selection.take() else {
            return;
        };
        match pending {
            crate::InternalSelection::Clear => {
                // Only clear the host clipboard if we are the current owner; if the user
                // copied something in a host app after the internal copy, leave it alone.
                if self.state.current_source.is_some() {
                    self.state.current_source = None;
                    if self.state.last_serial != 0 {
                        self.state
                            .data_device
                            .set_selection(None, self.state.last_serial);
                    }
                }
            }
            crate::InternalSelection::Pull(mimes) => {
                let Some(mime) = pick_mime(&mimes) else {
                    return;
                };
                let Some((read_fd, write_fd)) = make_pipe() else {
                    return;
                };
                match smithay::wayland::selection::data_device::request_data_device_client_selection(
                    &agent.seat,
                    mime,
                    write_fd,
                ) {
                    Ok(()) => {
                        self.state.internal_gen = self.state.internal_gen.wrapping_add(1);
                        let gen = self.state.internal_gen;
                        let tx = self.state.clip_tx.clone();
                        spawn_reader(read_fd, tx, move |text| ClipMsg::Internal { gen, text });
                    }
                    Err(e) => {
                        eprintln!("[mirror] internal selection request: {e}");
                    }
                }
            }
        }
    }

    fn apply_clip(&mut self, agent: &mut Agent, msg: ClipMsg) {
        match msg {
            ClipMsg::Host { gen, text } => {
                if gen != self.state.host_gen {
                    return;
                }
                // Our own host selection echoed back through the host compositor.
                // Only suppress while we still own the host selection: once another
                // client replaces it, our source is cancelled and the same text may be
                // a genuine copy from a host app.
                if self.state.current_source.is_some() {
                    if let Some(pos) = self
                        .state
                        .recent_internal_texts
                        .iter()
                        .rposition(|t| t == &text)
                    {
                        self.state.recent_internal_texts.remove(pos);
                        return;
                    }
                }
                self.state.last_host_text = Some(text.clone());
                agent.mirror_set_host_clipboard(text);
            }
            ClipMsg::Internal { gen, text } => {
                if gen != self.state.internal_gen {
                    return;
                }
                if Some(&text) == self.state.last_host_text.as_ref() {
                    return;
                }
                self.push_host_selection(text);
            }
        }
    }

    fn push_host_selection(&mut self, text: String) {
        if self.state.last_serial == 0 {
            eprintln!("[mirror] internal copy ignored: no host input serial yet");
            return;
        }
        let source = self
            .state
            .data_device_manager
            .create_data_source(&self.qh, SourceData { text: text.clone() });
        for mime in HOST_MIMES {
            source.offer(mime.to_string());
        }
        self.state
            .data_device
            .set_selection(Some(&source), self.state.last_serial);
        self.state.current_source = Some(source);
        if !self.state.recent_internal_texts.contains(&text) {
            self.state.recent_internal_texts.push_back(text);
            while self.state.recent_internal_texts.len() > 8 {
                self.state.recent_internal_texts.pop_front();
            }
        }
    }

    fn apply_host_events(&mut self, agent: &mut Agent, events: Vec<HostEvent>) {
        for ev in events {
            match ev {
                HostEvent::Focus(id) => {
                    agent.mirror_focus(id);
                }
                HostEvent::PointerMotion { id, x, y } => {
                    let (bar_h, grabbed) = self
                        .state
                        .window_index(id)
                        .map(|i| {
                            let w = &self.state.windows[i];
                            (w.bar_h, w.pointer_grabbed)
                        })
                        .unwrap_or((BAR_H, false));
                    let cy = y - bar_h as f64;
                    if grabbed || cy >= 0.0 {
                        agent.mirror_pointer_motion(id, x, cy);
                    }
                }
                HostEvent::PointerButton {
                    id,
                    x,
                    y,
                    button,
                    pressed,
                    serial,
                } => {
                    let Some(idx) = self.state.window_index(id) else {
                        continue;
                    };
                    let bar_h = self.state.windows[idx].bar_h;
                    let win_w = self.state.windows[idx].content_w;
                    if (y as i32) < bar_h {
                        if button == 0x110 && pressed {
                            if (x as i32) >= win_w - CLOSE_W {
                                agent.mirror_close(id);
                            } else {
                                self.state.windows[idx]
                                    .toplevel
                                    ._move(&self.state.seat, serial);
                            }
                        }
                    } else {
                        let cy = y - bar_h as f64;
                        if pressed {
                            self.state.windows[idx].pointer_grabbed = true;
                        } else {
                            self.state.windows[idx].pointer_grabbed = false;
                        }
                        agent.mirror_pointer_button(id, x, cy, button, pressed);
                    }
                }
                HostEvent::PointerAxis { id, x, y, dy } => {
                    let bar_h = self
                        .state
                        .window_index(id)
                        .map(|i| self.state.windows[i].bar_h)
                        .unwrap_or(BAR_H);
                    if y >= bar_h as f64 {
                        agent.mirror_scroll(id, x, y - bar_h as f64, dy);
                    }
                }
                HostEvent::Key { id, code, pressed } => {
                    agent.mirror_key(id, code, pressed);
                }
                HostEvent::Close(id) => {
                    agent.mirror_close(id);
                }
            }
        }
    }

    fn sync_windows(&mut self, agent: &mut Agent) {
        let live_ids: HashSet<u32> = agent.windows.iter().map(|w| w.id).collect();
        let mut snaps = Vec::new();
        for w in &agent.windows {
            let Some((cw, ch)) = crate::image_size(w.toplevel.wl_surface()) else {
                continue;
            };
            if cw <= 0 || ch <= 0 {
                continue;
            }
            snaps.push(Snap {
                id: w.id,
                title: w.title.clone(),
                w: cw,
                h: ch,
                seq: w.content_seq,
            });
        }

        // Remove host windows whose internal toplevel is gone.
        let mut i = 0;
        while i < self.state.windows.len() {
            if !live_ids.contains(&self.state.windows[i].internal_id) {
                let hw = self.state.windows.remove(i);
                self.retire_host_window(hw);
            } else {
                i += 1;
            }
        }

        for snap in snaps {
            if let Some(idx) = self.state.window_index(snap.id) {
                let hw = &mut self.state.windows[idx];
                if hw.title != snap.title {
                    hw.title = snap.title;
                    hw.toplevel
                        .set_title(host_title(&hw.title, snap.id));
                    hw.dirty = true;
                }
                if hw.content_w != snap.w || hw.content_h != snap.h {
                    hw.content_w = snap.w;
                    hw.content_h = snap.h;
                    hw.size_dirty = true;
                    hw.dirty = true;
                }
                if hw.content_seq_seen != snap.seq {
                    hw.content_seq_seen = snap.seq;
                    hw.dirty = true;
                }
                if hw.size_dirty {
                    resize_host_window(hw, &mut self.state.retired_buffers);
                }
            } else {
                self.create_host_window(&snap);
            }
        }
    }

    fn create_host_window(&mut self, snap: &Snap) {
        let surface = self.state.compositor.create_surface(&self.qh, ());
        let xdg_surface = self
            .state
            .wm_base
            .get_xdg_surface(&surface, &self.qh, snap.id);
        let toplevel = xdg_surface.get_toplevel(&self.qh, snap.id);
        let decoration = self.state.decoration_manager.as_ref().map(|dm| {
            let d = dm.get_toplevel_decoration(&toplevel, &self.qh, snap.id);
            d.set_mode(zxdg_toplevel_decoration_v1::Mode::ClientSide);
            d
        });
        let title = snap.title.clone();
        let (w, h) = (snap.w, snap.h);
        toplevel.set_title(host_title(&title, snap.id));
        toplevel.set_app_id("agentc".to_string());
        toplevel.set_min_size(w, h + BAR_H);
        toplevel.set_max_size(w, h + BAR_H);
        xdg_surface.set_window_geometry(0, 0, w, h + BAR_H);
        surface.commit();
        self.state.windows.push(HostWindow {
            internal_id: snap.id,
            surface,
            xdg_surface,
            toplevel,
            decoration,
            buffers: Vec::new(),
            content_w: w,
            content_h: h,
            bar_h: BAR_H,
            size_dirty: false,
            title,
            content_seq_seen: snap.seq,
            configured: false,
            pending_configure: Vec::new(),
            dirty: true,
            pointer_pos: (0.0, 0.0),
            pointer_grabbed: false,
        });
        eprintln!(
            "[mirror] host window for internal #{} ({}x{} + titlebar)",
            snap.id,
            w,
            h
        );
    }

    fn retire_host_window(&mut self, mut hw: HostWindow) {
        if let Some(d) = hw.decoration.take() {
            d.destroy();
        }
        hw.toplevel.destroy();
        hw.xdg_surface.destroy();
        hw.surface.destroy();
        for b in hw.buffers.drain(..) {
            if b.busy {
                self.state.retired_buffers.push(b);
            } else {
                drop(b);
            }
        }
        eprintln!("[mirror] host window for internal #{} destroyed", hw.internal_id);
    }

    fn paint_dirty(&mut self, agent: &mut Agent) {
        let ids: Vec<u32> = self
            .state
            .windows
            .iter()
            .filter(|w| w.dirty)
            .map(|w| w.internal_id)
            .collect();
        for id in ids {
            let Some(idx) = self.state.window_index(id) else {
                continue;
            };
            self.paint_window(agent, idx);
        }
    }

    fn paint_window(&mut self, agent: &mut Agent, idx: usize) {
        let id = self.state.windows[idx].internal_id;
        if !self.state.windows[idx].configured {
            return;
        }
        let Some((content, cw, ch)) = agent.render_window(id) else {
            return;
        };
        let cw = cw as i32;
        let ch = ch as i32;
        if cw <= 0 || ch <= 0 {
            return;
        }

        {
            let hw = &mut self.state.windows[idx];
            if hw.content_w != cw || hw.content_h != ch {
                hw.content_w = cw;
                hw.content_h = ch;
                hw.size_dirty = true;
                hw.dirty = true;
            }
            if hw.size_dirty {
                resize_host_window(hw, &mut self.state.retired_buffers);
            }
        }

        let (bar_h, total_w, total_h, title) = {
            let hw = &self.state.windows[idx];
            (
                hw.bar_h,
                hw.content_w,
                hw.content_h + hw.bar_h,
                host_title(&hw.title, id),
            )
        };
        if total_w <= 0 || total_h <= 0 {
            return;
        }

        // Find or create a free buffer with the right size.
        let mut buf_pos = self.state.windows[idx]
            .buffers
            .iter()
            .position(|b| !b.busy && b.width == total_w && b.height == total_h);
        if buf_pos.is_none() {
            if self.state.windows[idx].buffers.len() < 2 {
                match create_shm_buffer(&self.state.shm, &self.qh, total_w, total_h) {
                    Ok(b) => {
                        let hw = &mut self.state.windows[idx];
                        hw.buffers.push(b);
                        buf_pos = Some(hw.buffers.len() - 1);
                    }
                    Err(e) => {
                        eprintln!("[mirror] shm buffer: {e}");
                        return;
                    }
                }
            } else {
                // Both buffers are still held by the host compositor; retry on release.
                return;
            }
        }
        let pos = buf_pos.unwrap();

        {
            let hw = &mut self.state.windows[idx];
            let buf = &mut hw.buffers[pos];
            // Copy content RGBA -> shm BGRA below the titlebar.
            for row in 0..ch as usize {
                let src_off = row * cw as usize * 4;
                let dst_off = (bar_h as usize + row) * buf.stride as usize;
                let src = &content[src_off..src_off + cw as usize * 4];
                let dst = unsafe {
                    std::slice::from_raw_parts_mut(buf.ptr.add(dst_off), cw as usize * 4)
                };
                for px in 0..cw as usize {
                    let s = px * 4;
                    dst[s] = src[s + 2];
                    dst[s + 1] = src[s + 1];
                    dst[s + 2] = src[s];
                    dst[s + 3] = 255;
                }
            }
            if bar_h > 0 {
                draw_titlebar(buf, total_w, total_h, bar_h, &title);
            }

            if let Some(serial) = hw.pending_configure.drain(..).last() {
                hw.xdg_surface.ack_configure(serial);
            }
            hw.surface.damage(0, 0, total_w, total_h);
            hw.surface.attach(Some(&buf.buffer), 0, 0);
            hw.surface.commit();
            buf.busy = true;
            hw.dirty = false;
        }
    }
}

// ---------------------------------------------------------------- dispatch impls

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for HostState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(HostState: ignore wl_compositor::WlCompositor);
delegate_noop!(HostState: ignore wl_shm::WlShm);
delegate_noop!(HostState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(HostState: ignore wl_surface::WlSurface);
delegate_noop!(HostState: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(HostState: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);

impl Dispatch<wl_seat::WlSeat, ()> for HostState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let caps = match capabilities {
                WEnum::Value(c) => c,
                _ => return,
            };
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.last_serial = serial;
                if let Some(id) = state.window_id_for_surface(&surface) {
                    state.pointer_focus = Some(id);
                    if let Some(i) = state.window_index(id) {
                        state.windows[i].pointer_pos = (surface_x, surface_y);
                    }
                    state.events.push(HostEvent::PointerMotion {
                        id,
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Leave { serial, surface } => {
                state.last_serial = serial;
                if let Some(id) = state.window_id_for_surface(&surface) {
                    if state.pointer_focus == Some(id) {
                        state.pointer_focus = None;
                    }
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(id) = state.pointer_focus {
                    if let Some(i) = state.window_index(id) {
                        state.windows[i].pointer_pos = (surface_x, surface_y);
                    }
                    state.events.push(HostEvent::PointerMotion {
                        id,
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: btn_state,
                ..
            } => {
                state.last_serial = serial;
                let pressed = match btn_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => true,
                    WEnum::Value(wl_pointer::ButtonState::Released) => false,
                    _ => return,
                };
                if let Some(id) = state.pointer_focus {
                    let (x, y) = state
                        .window_index(id)
                        .map(|i| state.windows[i].pointer_pos)
                        .unwrap_or((0.0, 0.0));
                    state.events.push(HostEvent::PointerButton {
                        id,
                        x,
                        y,
                        button,
                        pressed,
                        serial,
                    });
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if matches!(axis, WEnum::Value(wl_pointer::Axis::VerticalScroll)) {
                    if let Some(id) = state.pointer_focus {
                        let (x, y) = state
                            .window_index(id)
                            .map(|i| state.windows[i].pointer_pos)
                            .unwrap_or((0.0, 0.0));
                        state.events.push(HostEvent::PointerAxis { id, x, y, dy: value });
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter {
                serial,
                surface,
                ..
            } => {
                state.last_serial = serial;
                if let Some(id) = state.window_id_for_surface(&surface) {
                    state.keyboard_focus = Some(id);
                    state.pressed_keys.clear();
                    state.events.push(HostEvent::Focus(id));
                }
            }
            wl_keyboard::Event::Leave { serial, surface } => {
                state.last_serial = serial;
                if let Some(id) = state.window_id_for_surface(&surface) {
                    if state.keyboard_focus == Some(id) {
                        let held: Vec<u32> = state.pressed_keys.drain().collect();
                        for code in held {
                            state.events.push(HostEvent::Key {
                                id,
                                code,
                                pressed: false,
                            });
                        }
                        state.keyboard_focus = None;
                    }
                }
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: key_state,
                ..
            } => {
                state.last_serial = serial;
                let pressed = match key_state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => true,
                    WEnum::Value(wl_keyboard::KeyState::Released) => false,
                    _ => return,
                };
                if let Some(id) = state.keyboard_focus {
                    if pressed {
                        state.pressed_keys.insert(key);
                    } else {
                        state.pressed_keys.remove(&key);
                    }
                    state.events.push(HostEvent::Key {
                        id,
                        code: key,
                        pressed,
                    });
                }
            }
            wl_keyboard::Event::Modifiers { serial, .. } => {
                state.last_serial = serial;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for HostState {
    fn event(
        state: &mut Self,
        proxy: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            let oid = proxy.id();
            let mut found = false;
            for w in state.windows.iter_mut() {
                for b in w.buffers.iter_mut() {
                    if b.buffer.id() == oid {
                        b.busy = false;
                        found = true;
                    }
                }
            }
            if !found {
                if let Some(pos) = state
                    .retired_buffers
                    .iter()
                    .position(|b| b.buffer.id() == oid)
                {
                    let b = state.retired_buffers.remove(pos);
                    drop(b);
                }
            }
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(
                    id.id(),
                    OfferInfo {
                        mime_types: Vec::new(),
                    },
                );
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = state.selection_offer.take() {
                    state.offers.remove(&old.id());
                    old.destroy();
                }
                if let Some(offer) = id {
                    state.selection_offer = Some(offer.clone());
                    if let Some(info) = state.offers.get(&offer.id()) {
                        if let Some(mime) = pick_mime(&info.mime_types) {
                            if let Some((read_fd, write_fd)) = make_pipe() {
                                offer.receive(mime, write_fd.as_fd());
                                drop(write_fd);
                                state.host_gen = state.host_gen.wrapping_add(1);
                                let gen = state.host_gen;
                                let tx = state.clip_tx.clone();
                                spawn_reader(read_fd, tx, move |text| {
                                    ClipMsg::Host { gen, text }
                                });
                            }
                        }
                    }
                }
            }
            wl_data_device::Event::Enter { id, .. } => {
                // Drag-and-drop is not bridged; discard the offer so it does not linger.
                if let Some(offer) = id {
                    state.offers.remove(&offer.id());
                    offer.destroy();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(HostState, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for HostState {
    fn event(
        state: &mut Self,
        proxy: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            if let Some(info) = state.offers.get_mut(&proxy.id()) {
                info.mime_types.push(mime_type);
            }
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, SourceData> for HostState {
    fn event(
        state: &mut Self,
        proxy: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        data: &SourceData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let mut f = File::from(fd);
                let _ = f.write_all(data.text.as_bytes());
            }
            wl_data_source::Event::Cancelled => {
                if state
                    .current_source
                    .as_ref()
                    .map(|s| s.id() == proxy.id())
                    .unwrap_or(false)
                {
                    state.current_source = None;
                }
                proxy.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for HostState {
    fn event(
        _state: &mut Self,
        proxy: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            proxy.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, u32> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            if let Some(i) = state.window_index(*id) {
                state.windows[i].pending_configure.push(serial);
                state.windows[i].configured = true;
                state.windows[i].dirty = true;
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, u32> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.events.push(HostEvent::Close(*id));
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, u32> for HostState {
    fn event(
        state: &mut Self,
        _proxy: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            let server_side = matches!(
                mode,
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide)
            );
            if let Some(i) = state.window_index(*id) {
                let want = if server_side { 0 } else { BAR_H };
                if state.windows[i].bar_h != want {
                    state.windows[i].bar_h = want;
                    state.windows[i].size_dirty = true;
                    state.windows[i].dirty = true;
                }
                if server_side {
                    eprintln!("[mirror] host chose server-side decorations for internal #{}", id);
                }
            }
        }
    }
}
