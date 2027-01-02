//! X11 backends (Linux only): the window list, full-screen capture from the
//! root window, Private-mode capture from the target's own window pixmaps
//! (Composite), XTest input for drive mode and the XInput2 monitor.
//!
//! The Xvfb end-to-end tests (`clients/linux/scripts/e2e.sh`) exercise it on a
//! Linux runner.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame, Input, LastJpeg, Opened};
use freefall_client_core::picture::Pixels;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo, black_out};
use freefall_client_core::protocol::{DisplayInfo, Mode};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::cookie::Cookie;
use x11rb::errors::ConnectionError;
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GetPropertyReply, ImageFormat,
    ImageOrder, MapState, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::x11_utils::TryParse;

use crate::drawn::Drawn;
use crate::drive::{self, DriveOs, Driver, OFF_TARGET_NOW};
use crate::input::{self, Op};
use crate::keysyms::{self, KeyMap};
use crate::monitor::{self, InputCount, Posted};
use crate::pixels::{self, Canvas, PixelFormat};
use crate::proc::ProcProbe;
use crate::target::Candidate;
use crate::wayland_keys::{Cap, Layout};
use crate::windows::{self, Owned, PaintTracker, X11Window};

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("x11: {err}")
}

type Asked<'c, R> = Vec<Option<Cookie<'c, RustConnection, R>>>;

/// Send one question for each of `items`, without waiting. [`answers`] then
/// reads them all, so a hundred windows cost one wait and not a hundred.
fn ask<'c, T, R>(
    items: &[T],
    question: impl Fn(&T) -> Result<Cookie<'c, RustConnection, R>, ConnectionError>,
) -> Asked<'c, R> {
    items.iter().map(|i| question(i).ok()).collect()
}

/// The answers in the order asked. None: the window is gone.
fn answers<R: TryParse>(asked: Asked<'_, R>) -> Vec<Option<R>> {
    asked.into_iter().map(|c| c?.reply().ok()).collect()
}

/// A property's 32-bit values; none when it is not there.
fn words(r: Option<&GetPropertyReply>) -> Vec<u32> {
    r.and_then(|r| r.value32()).map(|v| v.collect()).unwrap_or_default()
}

fn text(r: Option<&GetPropertyReply>) -> String {
    r.map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default()
}

/// The names in a WM_CLASS property: the instance and the class.
fn class_names(r: Option<&GetPropertyReply>) -> Vec<String> {
    r.map_or(&[][..], |r| &r.value)
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

struct Atoms {
    client_list_stacking: u32,
    client_list: u32,
    wm_pid: u32,
    wm_state: u32,
    wm_state_hidden: u32,
    active_window: u32,
    net_wm_ping: u32,
    wm_protocols: u32,
}

/// Memory the X server writes pictures into (MIT-SHM), so they do not have
/// to come through the connection.
struct Shared {
    segment: u32,
    memory: File,
    size: u32,
    /// Whether the last picture came through it.
    used: bool,
}

impl Shared {
    /// The picture of `size` bytes in it. A few rows at a time, so that they
    /// are still in the processor's cache when their pixels are taken: less
    /// than half the time of reading it all first.
    fn rgb(&self, size: u32, w: u32, h: u32, stride: usize, f: PixelFormat) -> Option<Vec<u8>> {
        const ROWS: u32 = 16;
        if (size as usize) < stride * h as usize {
            return None;
        }
        let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
        let mut band = vec![0; stride * ROWS.min(h) as usize];
        for y in (0..h).step_by(ROWS as usize) {
            let rows = ROWS.min(h - y);
            let band = &mut band[..stride * rows as usize];
            self.memory.read_exact_at(band, y as u64 * stride as u64).ok()?;
            pixels::add_rgb(&mut rgb, band, w, rows, stride, f).ok()?;
        }
        Some(rgb)
    }
}

/// One X connection with what every backend needs from it.
pub struct X11 {
    conn: RustConnection,
    screen: usize,
    root: Window,
    atoms: Atoms,
    /// None: nothing read yet. Some(None): this server can not share memory
    /// (another computer's, an old one).
    shared: RefCell<Option<Option<Shared>>>,
}

impl X11 {
    pub fn connect() -> Result<X11, String> {
        X11::connect_to(None)
    }

    /// `display`: None is the one that $DISPLAY names.
    pub fn connect_to(display: Option<&str>) -> Result<X11, String> {
        let (conn, screen) = RustConnection::connect(display).map_err(e)?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| -> Result<u32, String> {
            Ok(conn.intern_atom(false, name).map_err(e)?.reply().map_err(e)?.atom)
        };
        let atoms = Atoms {
            client_list_stacking: atom(b"_NET_CLIENT_LIST_STACKING")?,
            client_list: atom(b"_NET_CLIENT_LIST")?,
            wm_pid: atom(b"_NET_WM_PID")?,
            wm_state: atom(b"_NET_WM_STATE")?,
            wm_state_hidden: atom(b"_NET_WM_STATE_HIDDEN")?,
            active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            net_wm_ping: atom(b"_NET_WM_PING")?,
            wm_protocols: atom(b"WM_PROTOCOLS")?,
        };
        Ok(X11 {
            conn,
            screen,
            root,
            atoms,
            shared: RefCell::new(None),
        })
    }

    fn prop32(&self, w: Window, prop: u32, kind: impl Into<u32>, max: u32) -> Vec<u32> {
        let asked = self.conn.get_property(false, w, prop, kind.into(), 0, max);
        words(asked.ok().and_then(|c| c.reply().ok()).as_ref())
    }

    /// Top-level ancestor (child of the root) of `w`.
    fn frame_of(&self, w: Window) -> Option<Window> {
        self.frames_of(&[w])[0]
    }

    /// [`Self::frame_of`] for many windows: one wait per level of the tree.
    fn frames_of(&self, windows: &[Window]) -> Vec<Option<Window>> {
        let mut found = vec![None; windows.len()];
        let mut climbing: Vec<(usize, Window)> = windows.iter().copied().enumerate().collect();
        for _ in 0..32 {
            if climbing.is_empty() {
                break;
            }
            let trees = answers(ask(&climbing, |(_, w)| self.conn.query_tree(*w)));
            let mut next = Vec::new();
            for ((i, w), tree) in climbing.into_iter().zip(trees) {
                match tree.map(|t| t.parent) {
                    Some(p) if p == self.root || p == x11rb::NONE => found[i] = Some(w),
                    Some(p) => next.push((i, p)),
                    None => {} // the window is gone
                }
            }
            climbing = next;
        }
        found
    }

    /// What there is to know about each window; one that is gone is left out.
    /// `extras`: windows that count only as an override-redirect one.
    fn describe(&self, ids: &[Window], extras: &[Window]) -> Vec<X11Window> {
        let c = &self.conn;
        let prop = |id: Window, prop: u32, kind: AtomEnum, max: u32| c.get_property(false, id, prop, kind, 0, max);
        let attrs = ask(ids, |id| c.get_window_attributes(*id));
        let geos = ask(ids, |id| c.get_geometry(*id));
        let ats = ask(ids, |id| c.translate_coordinates(*id, self.root, 0, 0));
        let pids = ask(ids, |id| prop(*id, self.atoms.wm_pid, AtomEnum::CARDINAL, 1));
        let states = ask(ids, |id| prop(*id, self.atoms.wm_state, AtomEnum::ATOM, 64));
        let (attrs, geos, ats) = (answers(attrs), answers(geos), answers(ats));
        let (pids, states) = (answers(pids), answers(states));
        let mut out = Vec::new();
        for (i, id) in ids.iter().copied().enumerate() {
            let (Some(attrs), Some(geo), Some(at)) = (&attrs[i], &geos[i], &ats[i]) else {
                continue;
            };
            let pid = words(pids[i].as_ref()).first().copied();
            if pid.is_none() || (extras.contains(&id) && !attrs.override_redirect) {
                continue;
            }
            out.push(X11Window {
                id,
                frame: id,
                pid,
                rect: [at.dst_x as i32, at.dst_y as i32, geo.width as i32, geo.height as i32],
                offset: [0, 0],
                viewable: attrs.map_state == MapState::VIEWABLE,
                hidden: words(states[i].as_ref()).contains(&self.atoms.wm_state_hidden),
            });
        }
        let ids: Vec<Window> = out.iter().map(|w| w.id).collect();
        let frames = self.frames_of(&ids);
        let inside = ask(&out.iter().zip(&frames).collect::<Vec<_>>(), |(w, frame)| {
            c.translate_coordinates(w.id, frame.unwrap_or(w.id), 0, 0)
        });
        out.into_iter()
            .zip(frames)
            .zip(answers(inside))
            .filter_map(|((mut w, frame), at)| {
                let at = at?;
                w.frame = frame?;
                w.offset = [at.dst_x as i32, at.dst_y as i32];
                Some(w)
            })
            .collect()
    }

    /// Managed windows bottom to top (`_NET_CLIENT_LIST_STACKING`, else
    /// `_NET_CLIENT_LIST`), plus override-redirect top-levels (menus,
    /// tooltips) that carry a pid. Without a window manager: the root's
    /// mapped children that carry a pid.
    pub fn list(&self) -> Vec<X11Window> {
        self.stacked().0
    }

    /// [`Self::list`], and the `_NET_CLIENT_LIST_STACKING` it was made from.
    fn stacked(&self) -> (Vec<X11Window>, Vec<Window>) {
        let tree = self.conn.query_tree(self.root);
        let stacking = self.prop32(self.root, self.atoms.client_list_stacking, AtomEnum::WINDOW, 4096);
        let mut ids = stacking.clone();
        if ids.is_empty() {
            ids = self.prop32(self.root, self.atoms.client_list, AtomEnum::WINDOW, 4096);
        }
        let managed: HashSet<Window> = ids.iter().copied().collect();
        let listed = ids.len();
        let children = tree
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|t| t.children)
            .unwrap_or_default();
        ids.extend(children.into_iter().filter(|c| !managed.contains(c)));
        // Without a window manager every window counts, not only menus.
        let extras = if listed == 0 { &[] } else { &ids[listed..] };
        (self.describe(&ids, extras), stacking)
    }

    /// Monitors from RandR, primary first; the whole screen without RandR.
    pub fn monitors(&self) -> Vec<[f64; 4]> {
        let mut out: Vec<(bool, [f64; 4])> = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .map(|m| (m.primary, [m.x as f64, m.y as f64, m.width as f64, m.height as f64]))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|(primary, _)| !*primary);
        if out.is_empty() {
            let s = &self.conn.setup().roots[self.screen];
            out.push((true, [0.0, 0.0, s.width_in_pixels as f64, s.height_in_pixels as f64]));
        }
        out.into_iter().map(|(_, r)| r).collect()
    }

    fn format(&self, depth: u8, visual: u32) -> Result<PixelFormat, String> {
        let setup = self.conn.setup();
        let pf = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or("no pixmap format for the depth")?;
        let v = setup
            .roots
            .iter()
            .flat_map(|s| s.allowed_depths.iter())
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == visual)
            .ok_or("unknown visual")?;
        Ok(PixelFormat {
            bits_per_pixel: pf.bits_per_pixel,
            red_mask: v.red_mask,
            green_mask: v.green_mask,
            blue_mask: v.blue_mask,
            lsb_first: setup.image_byte_order == ImageOrder::LSB_FIRST,
        })
    }

    fn scanline_pad(&self, depth: u8) -> u8 {
        self.conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .map(|f| f.scanline_pad)
            .unwrap_or(32)
    }

    /// One rectangle of a drawable as RGB.
    fn image(&self, drawable: u32, visual: u32, x: i16, y: i16, w: u16, h: u16) -> Result<Vec<u8>, String> {
        let layout = |depth: u8, own: u32| -> Result<(PixelFormat, usize), String> {
            let f = self.format(depth, if own != x11rb::NONE { own } else { visual })?;
            let stride = pixels::x11_stride(w as u32, f.bits_per_pixel, self.scanline_pad(depth));
            Ok((f, stride))
        };
        let mut shared = self.shared.borrow_mut();
        let size = (u32::from(w) * u32::from(h)).saturating_mul(4);
        let small = |s: &Shared| s.size < size;
        if shared.as_ref().is_none_or(|s| s.as_ref().is_some_and(small)) {
            if let Some(Some(old)) = shared.take() {
                let _ = self.conn.shm_detach(old.segment);
            }
            *shared = Some(self.share(size));
        }
        if let Some(Some(s)) = shared.as_mut() {
            s.used = false;
            if let Some((depth, own, size)) = self.shared_image(s, drawable, x, y, w, h) {
                let (f, stride) = layout(depth, own)?;
                if let Some(rgb) = s.rgb(size, w as u32, h as u32, stride, f) {
                    s.used = true;
                    return Ok(rgb);
                }
            }
        }
        let r = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, w, h, !0)
            .map_err(e)?
            .reply()
            .map_err(e)?;
        let (f, stride) = layout(r.depth, r.visual)?;
        pixels::to_rgb(&r.data, w as u32, h as u32, stride, f)
    }

    /// Memory for pictures of up to `size` bytes. Ours is handed to the server
    /// and not asked from it: a connection that carries no file handles
    /// (`ssh -X`) then answers with an error, where x11rb panics on a reply
    /// without its handle.
    fn share(&self, size: u32) -> Option<Shared> {
        let segment = self.conn.generate_id().ok()?;
        let path = format!("/dev/shm/freefall-{}-{segment}", std::process::id());
        let mut new = File::options();
        let memory = new
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        std::fs::remove_file(&path).ok()?; // it lives on in the two handles
        // Written once, so that a full /dev/shm is an error here and not a
        // black picture later.
        let data = vec![0; size as usize];
        memory.write_all_at(&data, 0).ok()?;
        let handle = memory.try_clone().ok()?;
        self.conn.shm_attach_fd(segment, handle, false).ok()?.check().ok()?;
        Some(Shared {
            segment,
            memory,
            size,
            used: false,
        })
    }

    /// The rectangle in `s.memory`: its depth, visual and bytes. None: ask for
    /// it over the connection, which also says what is wrong.
    fn shared_image(&self, s: &Shared, drawable: u32, x: i16, y: i16, w: u16, h: u16) -> Option<(u8, u32, u32)> {
        let format = u8::from(ImageFormat::Z_PIXMAP);
        let asked = self.conn.shm_get_image(drawable, x, y, w, h, !0, format, s.segment, 0);
        let r = asked.ok()?.reply().ok()?;
        Some((r.depth, r.visual, r.size))
    }

    /// The keyboard as it is now: the keys, the active layout and Caps Lock.
    pub fn key_map(&self) -> Result<KeyMap, String> {
        let s = self.conn.setup();
        let (min, max) = (s.min_keycode, s.max_keycode);
        let r = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(e)?
            .reply()
            .map_err(e)?;
        // The core state carries the layout in bits 13 and 14 (XKB) and Caps
        // Lock in bit 1.
        let state = u16::from(self.conn.query_pointer(self.root).map_err(e)?.reply().map_err(e)?.mask);
        Ok(KeyMap {
            min_keycode: min,
            per_keycode: r.keysyms_per_keycode,
            syms: r.keysyms,
            group: ((state >> 13) & 3) as u8,
            caps_lock: state & 2 != 0,
        })
    }

    /// The desktop's keyboard layouts, when this is Xwayland. Which of them
    /// is active is only told to the window with the keyboard.
    pub fn wayland_layout(&self) -> Result<Option<Layout>, String> {
        if self.conn.extension_information("XWAYLAND").map_err(e)?.is_none() {
            return Ok(None);
        }
        self.conn.xkb_use_extension(1, 0).map_err(e)?.reply().map_err(e)?;
        let (none, no_mods) = (xkb::MapPart::default(), xkb::VMod::default());
        let map = self
            .conn
            .xkb_get_map(
                u16::from(xkb::ID::USE_CORE_KBD),
                xkb::MapPart::KEY_SYMS,
                none,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                no_mods,
                0,
                0,
                0,
                0,
                0,
                0,
            )
            .map_err(e)?
            .reply()
            .map_err(e)?;
        let keys = map.map.syms_rtrn.ok_or("the X server lists no keys")?;
        let cap = |(i, k): (usize, xkb::KeySymMap)| Cap {
            // An X keycode is the kernel's plus 8.
            place: i32::from(map.first_key_sym) + i as i32 - 8,
            // The low half of group_info is how many layouts the key has.
            layouts: k
                .syms
                .chunks(usize::from(k.width.max(1)))
                .take(usize::from(k.group_info & 0x0f))
                .map(<[u32]>::to_vec)
                .collect(),
        };
        Ok(Some(Layout(keys.into_iter().enumerate().map(cap).collect())))
    }

    /// The app window around `w` that answers _NET_WM_PING, if it says so.
    fn pingable(&self, mut w: Window) -> Option<Window> {
        while w != self.root && w != x11rb::NONE {
            let protocols = self.prop32(w, self.atoms.wm_protocols, AtomEnum::ATOM, 64);
            if !protocols.is_empty() {
                return protocols.contains(&self.atoms.net_wm_ping).then_some(w);
            }
            w = self.conn.query_tree(w).ok()?.reply().ok()?.parent;
        }
        None
    }

    /// Ask `window` whether its app is there, and wait for the answer: it
    /// comes once the app handled every event sent to it before. False: none
    /// within `wait`.
    fn ping(&self, window: Window, wait: Duration) -> Result<bool, String> {
        // Any number: the answer repeats it.
        let id = self.conn.generate_id().map_err(e)?;
        let listen = |mask: EventMask| -> Result<(), String> {
            let on_root = ChangeWindowAttributesAux::new().event_mask(mask);
            self.conn.change_window_attributes(self.root, &on_root).map_err(e)?;
            Ok(())
        };
        // GTK answers to the first, Qt 5 to the second.
        listen(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY)?;
        let data = [self.atoms.net_wm_ping, id, window, 0, 0];
        let question = xproto::ClientMessageEvent::new(32, window, self.atoms.wm_protocols, data);
        self.conn
            .send_event(false, window, EventMask::NO_EVENT, question)
            .map_err(e)?;
        self.conn.flush().map_err(e)?;
        let deadline = Instant::now() + wait;
        let mut answered = false;
        while !answered && Instant::now() < deadline {
            match self.conn.poll_for_event().map_err(e)? {
                Some(Event::ClientMessage(m)) => {
                    answered = m.window == self.root && m.format == 32 && m.data.as_data32()[..2] == data[..2];
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        listen(EventMask::NO_EVENT)?;
        self.conn.sync().map_err(e)?;
        while self.conn.poll_for_event().map_err(e)?.is_some() {}
        Ok(answered)
    }

    /// The window with the keyboard: what the window manager calls active,
    /// or, without one, the focus window. None when it is unclear.
    pub fn active(&self) -> Option<Window> {
        let managed = self
            .prop32(self.root, self.atoms.active_window, AtomEnum::WINDOW, 1)
            .first()
            .copied()
            .filter(|w| *w != x11rb::NONE);
        managed.or_else(|| {
            let w = self.conn.get_input_focus().ok()?.reply().ok()?.focus;
            // 0 is no focus, 1 is "wherever the pointer is".
            (w > 1 && w != self.root).then_some(w)
        })
    }

    /// The window that has the keyboard as the window manager says and as the
    /// server says. One changes before the other.
    fn front(&self) -> Result<[Window; 2], String> {
        let active = self
            .conn
            .get_property(false, self.root, self.atoms.active_window, AtomEnum::WINDOW, 0, 1)
            .map_err(e)?;
        let focus = self.conn.get_input_focus().map_err(e)?;
        let active = words(Some(&active.reply().map_err(e)?));
        Ok([
            active.first().copied().unwrap_or(x11rb::NONE),
            focus.reply().map_err(e)?.focus,
        ])
    }

    /// The app instance behind a window (a client window, a frame around one
    /// or a window inside one).
    fn owner_of(&self, w: Window) -> Option<TargetBinding> {
        let frame = self.frame_of(w)?;
        let pid = self.list().into_iter().rev().find(|x| x.frame == frame)?.pid?;
        let start_time = ProcProbe.start_time(pid)?;
        Some(TargetBinding { pid, start_time })
    }

    /// Ask the window manager to give `w` the keyboard (without one, take it).
    pub fn activate(&self, w: Window) -> Result<(), String> {
        let current = self.active().unwrap_or(x11rb::NONE);
        if self
            .prop32(self.root, self.atoms.active_window, AtomEnum::WINDOW, 1)
            .is_empty()
        {
            self.conn
                .set_input_focus(xproto::InputFocus::PARENT, w, x11rb::CURRENT_TIME)
                .map_err(e)?;
        } else {
            // Source 2: a pager or tool acting for the user.
            let event = xproto::ClientMessageEvent::new(32, w, self.atoms.active_window, [2u32, 0, current, 0, 0]);
            self.conn
                .send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                )
                .map_err(e)?;
        }
        self.conn.sync().map_err(e)
    }

    /// Bring the topmost window with one of these WM_CLASS names (lowercase)
    /// to the front, a minimized one too, and say whether it is there. Only
    /// windows a window manager lists count.
    pub fn bring_forward(&self, classes: &[String]) -> bool {
        let stacked = self.prop32(self.root, self.atoms.client_list_stacking, AtomEnum::WINDOW, 4096);
        let Some(w) = stacked
            .into_iter()
            .rev()
            .find(|w| self.classes(*w).iter().any(|c| classes.contains(&c.to_lowercase())))
        else {
            return false;
        };
        if self.activate(w).is_err() {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.active() != Some(w) {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// The pointer position in root coordinates.
    pub fn pointer(&self) -> Result<(i16, i16), String> {
        let p = self.conn.query_pointer(self.root).map_err(e)?.reply().map_err(e)?;
        Ok((p.root_x, p.root_y))
    }

    /// Candidates for `--private`: every process that owns a window, by
    /// /proc name, executable and WM_CLASS.
    pub fn candidates(&self, probe: &dyn ProcessProbe) -> Vec<Candidate> {
        let mut out = Vec::new();
        for w in self.list() {
            let Some(pid) = w.pid else { continue };
            let Some(start_time) = probe.start_time(pid) else {
                continue;
            };
            out.push(Candidate {
                binding: TargetBinding { pid, start_time },
                names: self.app_names(&w),
            });
        }
        out
    }

    /// The names a window's app goes by: /proc name, executable, WM_CLASS.
    fn app_names(&self, w: &X11Window) -> Vec<String> {
        let mut names = w.pid.map(crate::proc::names).unwrap_or_default();
        names.extend(self.classes(w.id));
        names
    }

    /// WM_CLASS: the window's instance and class name.
    fn classes(&self, id: Window) -> Vec<String> {
        class_names(answers(ask(&[id], |id| self.ask_class(*id)))[0].as_ref())
    }

    fn ask_class(&self, id: Window) -> Result<Cookie<'_, RustConnection, GetPropertyReply>, ConnectionError> {
        self.conn
            .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
    }

    fn ask_title(&self, id: Window) -> Result<Cookie<'_, RustConnection, GetPropertyReply>, ConnectionError> {
        self.conn
            .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 256)
    }

    /// WM_NAME, the title most toolkits also set (any type, read as text).
    pub fn title(&self, id: Window) -> String {
        text(answers(ask(&[id], |id| self.ask_title(*id)))[0].as_ref())
    }

    /// The visible parts of password manager windows
    /// (windows::password_manager_rects). A window above covers one only
    /// when the window manager manages it (not a popup or an overlay) and
    /// its depth is not 32 bits (a 32-bit window may be translucent).
    pub fn password_manager_windows(&self) -> Vec<[f64; 4]> {
        self.password_manager_windows_for(None, &|_| true)
    }

    /// The same for a frame of only `target_pid`'s windows (Private mode).
    fn password_manager_windows_for(
        &self,
        target_pid: Option<u32>,
        target_painted: &dyn Fn(Window) -> bool,
    ) -> Vec<[f64; 4]> {
        let (windows, managed) = self.stacked();
        let classes = ask(&windows, |w| self.ask_class(w.id));
        let titles = ask(&windows, |w| self.ask_title(w.id));
        let frames = ask(&windows, |w| self.conn.get_geometry(w.frame));
        let (classes, titles, frames) = (answers(classes), answers(titles), answers(frames));
        let at: HashMap<Window, usize> = windows.iter().enumerate().map(|(i, w)| (w.id, i)).collect();
        let names = |w: &X11Window| {
            let mut names = w.pid.map(crate::proc::names).unwrap_or_default();
            names.extend(class_names(classes[at[&w.id]].as_ref()));
            names
        };
        let covers = |w: &X11Window| {
            // A target window that is not painted is not in the picture
            // either: a vault behind it shows there.
            if target_pid.is_some_and(|pid| w.pid == Some(pid)) && !target_painted(w.frame) {
                return false;
            }
            let depth = frames[at[&w.id]].as_ref().map(|g| g.depth);
            (managed.is_empty() || managed.contains(&w.id)) && depth.is_some_and(|d| d < 32)
        };
        let title = |id: u32| text(titles[at[&id]].as_ref());
        windows::password_manager_rects(&windows, target_pid, &names, &title, &covers)
    }
}

// ------------------------------------------------------------------ capture

/// Windows inside one app window that are asked to repaint. More than any
/// real app has; one that has more stays unpainted, so it is not shown.
const MAX_EXPOSED: usize = 2000;

pub struct X11Capture {
    x: X11,
    probe: ProcProbe,
    /// Private mode: the only app instance frames may be built from.
    target: Option<TargetBinding>,
    /// Frames this capture redirected (Automatic) with their Damage object
    /// and the app's own window inside; unredirected and destroyed on drop.
    redirected: RefCell<HashMap<Window, (u32, Window)>>,
    /// Which redirected frames hold only their app's own pixels.
    paint: RefCell<PaintTracker>,
    private_ok: bool,
    /// Made when `drawn` is first asked. The inner None: not on this server.
    drawn: Option<Option<Drawn>>,
    last: LastJpeg<Canvas>,
}

impl X11Capture {
    pub fn new(x: X11, target: Option<TargetBinding>) -> Result<X11Capture, String> {
        let has = |name: &'static str| x.conn.extension_information(name).ok().flatten().is_some();
        let private_ok = has(composite::X11_EXTENSION_NAME)
            && has(damage::X11_EXTENSION_NAME)
            && x.conn
                .composite_query_version(0, 4)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
            && x.conn
                .damage_query_version(1, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
        if target.is_some() && !private_ok {
            return Err("Private mode needs the X Composite and Damage extensions, which this X server lacks".into());
        }
        if target.is_some() {
            // Every top-level window that moves, comes or goes: see
            // `PaintTracker::on_uncovered`.
            x.conn
                .change_window_attributes(
                    x.root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
                )
                .map_err(e)?
                .check()
                .map_err(e)?;
        }
        Ok(X11Capture {
            x,
            probe: ProcProbe,
            target,
            redirected: RefCell::new(HashMap::new()),
            paint: RefCell::new(PaintTracker::default()),
            private_ok,
            drawn: None,
            last: LastJpeg::default(),
        })
    }

    fn owned(&self) -> Vec<Owned> {
        windows::owned(&self.x.list(), &self.probe)
    }

    /// Redirect each of the target's frames once, watch it for drawing
    /// (Damage) and for map and size changes (StructureNotify), and ask the
    /// app to repaint it all. Frames seen before keep their state.
    fn track_target(&self, owned: &[Owned], target: TargetBinding) -> Result<(), String> {
        for o in owned
            .iter()
            .filter(|o| o.owner == target && o.win.viewable && !o.win.hidden)
        {
            let w = &o.win;
            let client = [w.offset[0], w.offset[1], w.rect[2], w.rect[3]];
            if self.paint.borrow().tracked(w.frame) {
                self.paint.borrow_mut().update_client(w.frame, client);
                continue;
            }
            let c = &self.x.conn;
            // Read before the redirect: a resize in between leaves a stale
            // size, so the next ConfigureNotify resets (never the reverse).
            let geo = c.get_geometry(w.frame).map_err(e)?.reply().map_err(e)?;
            c.composite_redirect_window(w.frame, composite::Redirect::AUTOMATIC)
                .map_err(e)?
                .check()
                .map_err(e)?;
            c.change_window_attributes(
                w.frame,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .map_err(e)?;
            // The exact parts drawn, each reported once: a bounding box would
            // cover pixels between two drawings that nobody drew, and raw
            // rectangles would pile up while no frame is taken.
            let damage = c.generate_id().map_err(e)?;
            c.damage_create(damage, w.frame, damage::ReportLevel::DELTA_RECTANGLES)
                .map_err(e)?;
            self.redirected.borrow_mut().insert(w.frame, (damage, w.id));
            self.paint
                .borrow_mut()
                .track(w.frame, client, [geo.width as i32, geo.height as i32]);
        }
        Ok(())
    }

    /// For each frame with a new pixmap: empty its Damage object (the server
    /// fills it when it is made, and it reports each part only once), and have
    /// the app draw everything again. Only reports after that count.
    fn ask_to_repaint(&self) -> Result<(), String> {
        let waiting = self.paint.borrow().waiting();
        for frame in waiting {
            let Some((damage, window)) = self.redirected.borrow().get(&frame).copied() else {
                continue;
            };
            let emptied = self
                .x
                .conn
                .damage_subtract(damage, x11rb::NONE, x11rb::NONE)
                .map_err(e)?
                .sequence_number();
            self.expose(window)?;
            self.paint.borrow_mut().count_from(frame, emptied);
        }
        Ok(())
    }

    /// Expose a window and every window inside it: clearing one leaves out the
    /// parts its children cover, and some apps draw in children only. A window
    /// that is gone or takes no drawing answers with an error, which means it
    /// just stays unpainted.
    fn expose(&self, window: Window) -> Result<(), String> {
        let c = &self.x.conn;
        let mut todo = vec![window];
        let mut done = 0;
        while let Some(w) = todo.pop() {
            c.clear_area(true, w, 0, 0, 0, 0).map_err(e)?;
            done += 1;
            if done + todo.len() < MAX_EXPOSED
                && let Ok(tree) = c.query_tree(w).map_err(e)?.reply()
            {
                todo.extend(tree.children);
            }
        }
        Ok(())
    }

    /// Apply every pending Damage, map and configure event.
    fn pump(&self) -> Result<(), String> {
        self.x.conn.sync().map_err(e)?;
        while let Some((event, sequence)) = self.x.conn.poll_for_event_with_sequence().map_err(e)? {
            let mut paint = self.paint.borrow_mut();
            // Sent before the server's own damage reports about it.
            if matches!(
                event,
                Event::ConfigureNotify(_)
                    | Event::MapNotify(_)
                    | Event::UnmapNotify(_)
                    | Event::DestroyNotify(_)
                    | Event::ReparentNotify(_)
                    | Event::GravityNotify(_)
                    | Event::CirculateNotify(_)
            ) {
                paint.on_uncovered();
            }
            match event {
                Event::DamageNotify(d) => {
                    paint.on_damage(
                        d.drawable,
                        [
                            d.area.x as i32,
                            d.area.y as i32,
                            d.area.width as i32,
                            d.area.height as i32,
                        ],
                        sequence,
                    );
                }
                Event::MapNotify(m) => paint.on_map_change(m.window),
                Event::UnmapNotify(u) => paint.on_map_change(u.window),
                Event::ConfigureNotify(c) => paint.on_configure(c.window, c.width as i32, c.height as i32),
                Event::DestroyNotify(d) => {
                    paint.forget(d.window);
                    self.redirected.borrow_mut().remove(&d.window);
                }
                _ => {}
            }
        }
        self.ask_to_repaint()?;
        self.x.conn.flush().map_err(e)
    }

    fn full(&self, plan: &CapturePlan) -> Result<Canvas, String> {
        let [x, y, w, h] = plan.region.map(|v| v.round() as i64);
        let root_visual = self.x.conn.setup().roots[self.x.screen].root_visual;
        let rgb = self
            .x
            .image(self.x.root, root_visual, x as i16, y as i16, w as u16, h as u16)?;
        Ok(Canvas {
            width: w as u32,
            height: h as u32,
            rgb,
        })
    }

    /// Paste only the target's own window pixmaps onto a black canvas.
    fn private(&mut self, target: TargetBinding, plan: &CapturePlan, display: [f64; 4]) -> Result<Canvas, String> {
        if !self.private_ok {
            return Err("no Composite or Damage".into());
        }
        let keep = plan.keep.as_deref().ok_or("Private mode without a window list")?;
        let owned = self.owned();
        self.track_target(&owned, target)?;
        self.pump()?;
        let sources = windows::private_sources(&owned, target, keep, display)?;
        let size = [plan.region[2].round() as u32, plan.region[3].round() as u32];
        let mut canvas = Canvas::black(size[0], size[1]);
        let mut reads = Vec::new();
        for w in &sources {
            // Not yet repainted since its pixmap was (re)made: its pixels may
            // be another window's. Leave it black.
            if !self.paint.borrow().painted(w.frame) {
                continue;
            }
            let visual = self
                .x
                .conn
                .get_window_attributes(w.frame)
                .map_err(e)?
                .reply()
                .map_err(e)?
                .visual;
            let pixmap = self.x.conn.generate_id().map_err(e)?;
            self.x
                .conn
                .composite_name_window_pixmap(w.frame, pixmap)
                .map_err(e)?
                .check()
                .map_err(e)?;
            let (cw, ch) = (
                w.rect[2].clamp(1, u16::MAX as i32) as u16,
                w.rect[3].clamp(1, u16::MAX as i32) as u16,
            );
            let rgb = self
                .x
                .image(pixmap, visual, w.offset[0] as i16, w.offset[1] as i16, cw, ch);
            let _ = self.x.conn.free_pixmap(pixmap);
            let rgb = rgb?;
            let clip = keep
                .iter()
                .map(|k| pixels::to_canvas(*k, plan.region, size))
                .find(|c| {
                    let r = pixels::to_canvas(w.rect.map(|v| v as f64), plan.region, size);
                    c[0] >= r[0] && c[1] >= r[1] && c[0] + c[2] <= r[0] + r[2] && c[1] + c[3] <= r[1] + r[3]
                })
                .ok_or("window outside the plan")?;
            let dx = (w.rect[0] as f64 - plan.region[0]).round() as i64;
            let dy = (w.rect[1] as f64 - plan.region[1]).round() as i64;
            reads.push((w.frame, (rgb, cw, ch, dx, dy, clip)));
        }
        // A resize or remap between the pump above and a read makes that read
        // a seed copy. Apply what arrived meanwhile; drop those windows.
        self.pump()?;
        let mut written = 0;
        for (rgb, cw, ch, dx, dy, clip) in self.paint.borrow().keep_painted(reads) {
            written += canvas.paste(&rgb, cw as u32, ch as u32, dx, dy, clip);
        }
        if written == 0 {
            return Err("no target pixels".into());
        }
        Ok(canvas)
    }
}

impl X11Capture {
    /// Whether the last picture came through shared memory.
    pub fn shares_memory(&self) -> bool {
        matches!(&*self.x.shared.borrow(), Some(Some(s)) if s.used)
    }

    /// The frame before its JPEG: password manager windows are black in it.
    fn picture(&mut self, display: u32, plan: &CapturePlan) -> Result<(Canvas, Option<TargetBinding>), String> {
        if let Some(Some(drawn)) = &mut self.drawn {
            drawn.follow(&self.redirected.borrow().keys().copied().collect::<Vec<_>>());
            drawn.reset();
        }
        let (mut canvas, owner) = self.grab_canvas(display, plan)?;
        // Before scaling.
        let hide = plan.hidden_after_grab(|| self.password_manager_windows_for(plan.target_pid));
        black_out(&mut canvas.rgb, canvas.width, canvas.height, 3, plan.region, &hide);
        Ok((canvas.fit_width(pixels::frame_width()), owner))
    }

    /// The frame before scaling and JPEG, with the owner it reports.
    pub fn grab_canvas(&mut self, display: u32, plan: &CapturePlan) -> Result<(Canvas, Option<TargetBinding>), String> {
        let bounds = self.display_bounds(display).ok_or("unknown display")?;
        match (plan.keep.is_some(), self.target) {
            (false, _) => Ok((self.full(plan)?, None)),
            // Private mode: built only from the target's windows. Any failure
            // means no frame, never a fallback to the full screen.
            (true, Some(t)) => Ok((self.private(t, plan, bounds)?, Some(t))),
            (true, None) => Err("Private mode without a bound target".into()),
        }
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        for (w, (damage, _)) in self.redirected.borrow_mut().drain() {
            let _ = self.x.conn.damage_destroy(damage);
            let _ = self
                .x
                .conn
                .composite_unredirect_window(w, composite::Redirect::AUTOMATIC);
        }
        let _ = self.x.conn.flush();
    }
}

impl Capture for X11Capture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.x
            .monitors()
            .iter()
            .enumerate()
            .map(|(i, m)| DisplayInfo {
                id: i as u32 + 1,
                width_pt: m[2],
                height_pt: m[3],
                scale: 1.0,
                origin: [m[0], m[1]],
            })
            .collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.x.monitors().get(display.checked_sub(1)? as usize).copied()
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let owned = self.owned();
        // A target window counts as on screen only once the app has drawn
        // over its whole pixmap after the redirect (Damage). Until then
        // Private mode sends no frame of it; on any X error, none at all.
        let tracked = self.target.is_some_and(|target| {
            self.private_ok && self.track_target(&owned, target).and_then(|_| self.pump()).is_ok()
        });
        let paint = self.paint.borrow();
        windows::private_infos(&owned, self.target, |frame| tracked && paint.painted(frame))
    }

    fn placed_windows(&self) -> Vec<WindowInfo> {
        self.windows(); // asks the target to draw, so its first picture comes sooner
        windows::placed(&self.owned())
    }

    fn password_manager_windows(&self) -> Vec<[f64; 4]> {
        self.x.password_manager_windows()
    }

    fn password_manager_windows_for(&self, target_pid: Option<u32>) -> Vec<[f64; 4]> {
        let paint = self.paint.borrow();
        self.x
            .password_manager_windows_for(target_pid, &|frame| paint.painted(frame))
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let (canvas, owner) = self.picture(display, plan)?;
        Ok(Frame {
            width: canvas.width,
            height: canvas.height,
            jpeg: self.last.of(canvas, |c| c.jpeg(pixels::JPEG_QUALITY))?,
            owner,
        })
    }

    fn grab_pixels(
        &mut self,
        display: u32,
        plan: &CapturePlan,
    ) -> Result<Option<(Pixels, Option<TargetBinding>)>, String> {
        let (canvas, owner) = self.picture(display, plan)?;
        Ok(canvas.pixels().map(|p| (p, owner)))
    }

    fn drawn(&mut self, limit: Duration) -> Option<bool> {
        self.drawn
            .get_or_insert_with(|| Drawn::watch(None))
            .as_ref()?
            .wait(limit)
    }

    fn processor_waits(&self) -> Option<Duration> {
        crate::proc::processor_waits()
    }
}

// ------------------------------------------------------------------ drive-mode input

/// The pause between typed characters. At 2 ms the text is still exact, but a
/// web page draws it so late that the next picture misses the last letters.
/// The portal keeps the usual pause: it is not measured.
const TYPE_GAP: Duration = Duration::from_millis(4);
/// How long apps get to read a changed keyboard map before a key of it is
/// sent, and the last such key before the map changes back.
const MAP_SETTLE: Duration = Duration::from_millis(80);
/// How long keys or a click wait for the first drawing after the click before
/// them. It comes 25 to 80 ms after a click in a web page, and after the page
/// has the click; one that changes nothing on the screen costs all of it. And
/// at least `drive::CLICK_GAP`: it may be something else that moved, such as the
/// text cursor of the field before.
const CLICK_DRAWN: Duration = Duration::from_millis(150);
/// A click waits until the screen stood still for this long after the keys
/// before it, or for twice the longest pause before a drawing: a slow page
/// draws one letter at a time. `CLICK_DRAWN` while none of them is drawn yet.
const KEYS_STILL: Duration = Duration::from_millis(60);
/// And at most this, and per key that longest pause or `KEYS_DRAWN`: something
/// else may move all the time.
const KEYS_LEAST: Duration = Duration::from_millis(150);
const KEYS_DRAWN: Duration = Duration::from_millis(20);
/// How long a busy app may take to read what was typed.
const APP_WAIT: Duration = Duration::from_secs(5);

/// The list of lent keycodes on the root window: keycode, plain keysym, Shift
/// keysym. The keyboard map outlives a client that is killed, and so does this.
/// The selection of the same name belongs to the Freefall that writes the list:
/// the server takes it away when that client is gone, however it ended.
const LENT_KEYS: &[u8] = b"_FREEFALL_LENT_KEYS";
/// More than all keycodes there are, in 32-bit values.
const LENT_KEYS_MAX: u32 = 4096;

/// The two columns on each lent keycode.
type Lent = HashMap<u8, [u32; 2]>;

/// A key that is down, and the Shift pressed with it to type its character.
#[derive(Debug, Clone, Copy)]
struct Down {
    code: u8,
    shift: Option<u8>,
}

/// XTest behind the drive rules: what is on the keyboard, which keycodes
/// carry borrowed characters, and which window is where.
struct XTest {
    x: X11,
    count: InputCount,
    posted: Posted,
    map: KeyMap,
    /// Characters the layout lacks, on keycodes no key uses: the two columns
    /// of each.
    borrowed: Vec<([u32; 2], u8)>,
    /// Every keycode that still carries something of ours, or of an earlier
    /// client that was killed: not in `map`, and given back when the session
    /// ends.
    lent: Lent,
    /// Where `lent` is written down for the client after this one. None:
    /// another Freefall that runs has it.
    list: Option<u32>,
    /// The keys of the line in progress, so a long one borrows many at a time.
    line: Vec<u32>,
    down: HashMap<u32, Down>,
    /// Private mode: the app, and the windows in front when it had the keyboard.
    front: Option<(TargetBinding, [Window; 2])>,
    /// Tells when an app has drawn something for a click or a key. None: this
    /// server cannot.
    drawn: Option<Drawn>,
    /// When the keys of the last line that had any began to go out.
    keys_from: Instant,
}

/// The list of lent keys, taken over: its name, and what an earlier client left
/// in the map. None and nothing while another Freefall has it: its keys are in
/// use.
fn take_list(x: &X11, map: &KeyMap) -> Result<(Option<u32>, Lent), String> {
    let c = &x.conn;
    let list = c.intern_atom(false, LENT_KEYS).map_err(e)?.reply().map_err(e)?.atom;
    let owner = c.get_selection_owner(list).map_err(e)?;
    let left = c.get_property(false, x.root, list, AtomEnum::CARDINAL, 0, LENT_KEYS_MAX);
    if owner.reply().map_err(e)?.owner != x11rb::NONE {
        return Ok((None, Lent::new()));
    }
    let left = left.map_err(e)?.reply().map_err(e)?;
    c.set_selection_owner(x.root, list, x11rb::CURRENT_TIME)
        .map_err(e)?
        .check()
        .map_err(e)?;
    let left = words(Some(&left))
        .chunks_exact(3)
        .filter_map(|key| Some((u8::try_from(key[0]).ok()?, [key[1], key[2]])))
        // What carries another character by now is the user's.
        .filter(|(code, pair)| *pair != [0, 0] && map.carries(*code, *pair))
        .collect();
    Ok((Some(list), left))
}

impl XTest {
    /// Write down what `lent` and `next` say, before the map changes.
    fn write_list(&self, next: &[([u32; 2], u8)]) -> Result<(), String> {
        let Some(list) = self.list else { return Ok(()) };
        let lent = self.lent.iter().map(|(code, pair)| (*pair, *code));
        let keys: Vec<u32> = lent
            .chain(next.iter().copied())
            .flat_map(|([low, high], code)| [u32::from(code), low, high])
            .collect();
        self.x
            .conn
            .change_property32(xproto::PropMode::REPLACE, self.x.root, list, AtomEnum::CARDINAL, &keys)
            .map_err(e)?;
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
        // The monitor must know it as the agent's before it can arrive.
        match kind {
            xproto::KEY_PRESS_EVENT => self.posted.press(monitor::XI_RAW_KEY_PRESS, detail.into()),
            xproto::BUTTON_PRESS_EVENT => self.posted.press(monitor::XI_RAW_BUTTON_PRESS, detail.into()),
            _ => {}
        }
        self.x
            .conn
            .xtest_fake_input(kind, detail, 0, self.x.root, x, y, 0)
            .map_err(e)?;
        Ok(())
    }

    fn key_event(&self, code: u8, press: bool) -> Result<(), String> {
        let kind = if press {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.fake(kind, code, 0, 0)
    }

    /// Put `pair` on `code` for every layout, so it types the same in each.
    fn assign(&self, code: u8, pair: [u32; 2]) -> Result<(), String> {
        let per = self.map.per_keycode.max(1);
        let syms: Vec<u32> = pair.iter().copied().cycle().take(per as usize).collect();
        self.x
            .conn
            .change_keyboard_mapping(1, code, per, &syms)
            .map_err(e)?
            .check()
            .map_err(e)
    }

    /// Whether typed text (not a shortcut) comes next: no modifier is down.
    fn typing(&self) -> bool {
        !self.down.keys().any(|k| keysyms::is_modifier(*k))
    }

    fn lookup(&self, sym: u32) -> Option<(u8, bool)> {
        // The real key, whatever the layout in use: only that one is a
        // modifier to the server.
        if keysyms::is_modifier(sym) {
            return self.map.modifier(sym).map(|code| (code, false));
        }
        let text = self.typing();
        self.borrowed
            .iter()
            .find_map(|(pair, code)| Some((*code, self.map.pair_shift(*pair, sym, text)?)))
            .or_else(|| self.map.find(sym, text))
    }

    /// Wait until the app in front has read the keys typed so far: a key read
    /// after its keycode got another character types that one. An app answers
    /// _NET_WM_PING after all that came before it; one that does not know it
    /// gets a moment.
    fn keys_read(&self) -> Result<(), String> {
        self.x.conn.sync().map_err(e)?;
        let answered = match self.x.active().and_then(|w| self.x.pingable(w)) {
            Some(window) => self.x.ping(window, APP_WAIT)?,
            None => true,
        };
        std::thread::sleep(MAP_SETTLE);
        if answered {
            Ok(())
        } else {
            Err("bad_command: the app in front does not respond, so typing stopped".into())
        }
    }

    /// Borrow keycodes for the characters of `wanted` the layout lacks, as
    /// xdotool does: as many as there are spare keys, the first ones first.
    /// Apps read a changed map late, so it changes for many characters at
    /// once and not for each.
    fn borrow(&mut self, wanted: &[u32]) -> Result<(), String> {
        let in_use: Vec<u8> = self.down.values().map(|d| d.code).collect();
        let mut spare = self.map.spare();
        spare.retain(|c| !in_use.contains(c));
        let pool = spare.len();
        let text = self.typing();
        let mut next: Vec<[u32; 2]> = Vec::new();
        for sym in wanted {
            let pair = keysyms::key_pair(*sym);
            if next.len() < pool
                && !keysyms::is_modifier(*sym)
                && self.map.find(*sym, text).is_none()
                && !next.contains(&pair)
            {
                next.push(pair);
            }
        }
        let missing: Vec<[u32; 2]> = next
            .iter()
            .filter(|p| !self.borrowed.iter().any(|(b, _)| b == *p))
            .copied()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let borrowed = &self.borrowed;
        spare.retain(|c| !borrowed.iter().any(|(_, code)| code == c));
        let mut free = spare;
        if free.len() < missing.len() {
            self.keys_read()?;
            self.borrowed.retain(|(pair, code)| {
                let keep = next.contains(pair) || in_use.contains(code);
                if !keep {
                    free.push(*code);
                }
                keep
            });
        }
        let next: Vec<([u32; 2], u8)> = missing.into_iter().zip(free).collect();
        self.write_list(&next)?;
        for (pair, code) in next {
            // Remembered first: a change that failed half way is given back.
            self.borrowed.push((pair, code));
            self.lent.insert(code, pair);
            self.assign(code, pair)?;
        }
        self.x.conn.sync().map_err(e)?;
        std::thread::sleep(MAP_SETTLE);
        Ok(())
    }

    fn press(&mut self, sym: u32) -> Result<(), String> {
        if self.lookup(sym).is_none() {
            if keysyms::is_modifier(sym) {
                return Err("bad_command: this keyboard has no such modifier key".into());
            }
            // What comes after it in the line is borrowed with it.
            let rest = match self.line.iter().position(|s| *s == sym) {
                Some(i) => self.line.split_off(i),
                None => vec![sym],
            };
            self.borrow(&rest)?;
            self.line = rest;
        }
        let (code, shift) = self
            .lookup(sym)
            .ok_or("bad_command: no free keycode for this character")?;
        if self.front.is_none() {
            return self.press_code(sym, code, shift);
        }
        // Between a look at the front and the key another window can take the
        // keyboard. Not while the server listens to this connection only.
        self.x.conn.grab_server().map_err(e)?;
        let sent = self.still_in_front().and_then(|ours| {
            if ours {
                self.press_code(sym, code, shift)
            } else {
                Err(OFF_TARGET_NOW.into())
            }
        });
        self.x.conn.ungrab_server().map_err(e)?;
        self.x.conn.flush().map_err(e)?;
        sent
    }

    fn still_in_front(&mut self) -> Result<bool, String> {
        match self.front {
            // Another window of the app may have come up since.
            Some((target, seen)) => Ok(self.x.front()? == seen || self.keys_on_target(target)?),
            None => Ok(true),
        }
    }

    fn press_code(&mut self, sym: u32, code: u8, shift: bool) -> Result<(), String> {
        // With Shift already held (`press shift+/`) it is not pressed again:
        // its release would end the hold.
        let shift_held = [0xffe1, 0xffe2].iter().any(|s| self.down.contains_key(s));
        let shift = if shift && !shift_held {
            Some(self.map.modifier(0xffe1).ok_or("the keyboard has no Shift key")?)
        } else {
            None
        };
        // Known before it goes out: a press that fails half way is let go too.
        self.down.insert(sym, Down { code, shift });
        if let Some(s) = shift {
            self.key_event(s, true)?;
        }
        self.key_event(code, true)
    }

    fn release(&mut self, sym: u32) -> Result<(), String> {
        // The keys that went down, whatever the layout says by now.
        let Some(d) = self.down.get(&sym).copied() else {
            return match self.map.find(sym, false) {
                Some((code, _)) => self.key_event(code, false),
                None => Ok(()),
            };
        };
        self.key_event(d.code, false)?;
        if let Some(s) = d.shift {
            self.key_event(s, false)?;
        }
        self.down.remove(&sym);
        Ok(())
    }

    fn give_back(&mut self) {
        if self.lent.is_empty() {
            return;
        }
        let _ = self.keys_read();
        // The user may have switched layouts since: a keycode that is theirs
        // now stays as it is.
        let now = self.x.key_map().ok();
        for (code, pair) in std::mem::take(&mut self.lent) {
            if now.as_ref().is_none_or(|m| m.carries(code, pair)) {
                let _ = self.assign(code, [0, 0]);
            }
        }
        self.borrowed.clear();
        if let Some(list) = self.list {
            let _ = self.x.conn.delete_property(self.x.root, list);
        }
        let _ = self.x.conn.sync();
    }
}

impl DriveOs for XTest {
    fn send(&mut self, op: &Op) -> Result<(), String> {
        match op {
            Op::Motion { x, y } => self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x.floor() as i16, y.floor() as i16),
            Op::Button { button, press } => {
                let kind = if *press {
                    xproto::BUTTON_PRESS_EVENT
                } else {
                    xproto::BUTTON_RELEASE_EVENT
                };
                self.fake(kind, keysyms::x_button(*button), 0, 0)
            }
            Op::Scroll { x_button, count } => {
                for _ in 0..*count {
                    self.fake(xproto::BUTTON_PRESS_EVENT, *x_button, 0, 0)?;
                    self.fake(xproto::BUTTON_RELEASE_EVENT, *x_button, 0, 0)?;
                }
                Ok(())
            }
            Op::Key { keysym, press: true } => self.press(*keysym),
            Op::Key { keysym, press: false } => self.release(*keysym),
            Op::Sleep { .. } => Ok(()),
        }
    }

    fn sync(&mut self) -> Result<(), String> {
        self.x.conn.sync().map_err(e)
    }

    fn user_holds_modifier(&mut self, _agent: &[u32]) -> Result<bool, String> {
        // By keycode: the Shift pressed for a capital letter is the agent's too.
        let ours: HashSet<u8> = self
            .down
            .values()
            .flat_map(|d| [Some(d.code), d.shift])
            .flatten()
            .collect();
        let keys = self.x.conn.query_keymap().map_err(e)?.reply().map_err(e)?.keys;
        Ok(keysyms::MODIFIERS
            .iter()
            .flat_map(|sym| self.map.codes(*sym))
            .any(|code| !ours.contains(&code) && keys[(code / 8) as usize] & (1 << (code % 8)) != 0))
    }

    fn prepare(&mut self, wanted: &[u32]) -> Result<(), String> {
        if wanted.is_empty() {
            return Ok(());
        }
        // Read for every line: the user may have switched layouts, which
        // rewrites the map. What no longer carries our character is theirs.
        self.map = self.x.key_map()?;
        let map = &self.map;
        self.lent.retain(|code, pair| map.carries(*code, *pair));
        let lent = &self.lent;
        self.borrowed.retain(|(_, code)| lent.contains_key(code));
        let ours: Vec<u8> = lent.keys().copied().collect();
        self.map.blank(&ours);
        self.line = wanted.to_vec();
        self.borrow(wanted)?;
        self.before_click(); // for the first drawing of these keys
        self.keys_from = Instant::now();
        Ok(())
    }

    fn user_input(&self) -> u64 {
        self.count.get()
    }

    fn before_click(&mut self) {
        if let Some(drawn) = &self.drawn {
            drawn.reset();
        }
    }

    fn after_click(&mut self, ago: Duration) {
        let start = Instant::now();
        let left = CLICK_DRAWN.saturating_sub(ago);
        if let Some(drawn) = &self.drawn {
            drawn.wait(left);
        }
        self.sleep(drive::CLICK_GAP.saturating_sub(ago + start.elapsed()));
    }

    fn after_keys(&mut self, ago: Duration, keys: u32) {
        // Long ago: the brain saw the screen stand still since.
        if ago >= KEYS_LEAST + KEYS_DRAWN * keys {
            return;
        }
        let start = Instant::now();
        // How long the page took to draw the first of them, or has taken so far.
        let last = start.checked_sub(ago).unwrap_or(start);
        let first = self.drawn.as_ref().and_then(Drawn::first);
        let mut still = if first.is_some() { KEYS_STILL } else { CLICK_DRAWN };
        let mut pause = first.unwrap_or(last).saturating_duration_since(self.keys_from);
        loop {
            let most = (KEYS_LEAST + pause.max(KEYS_DRAWN) * keys).min(drive::TYPED_MOST);
            let left = most.saturating_sub(ago + start.elapsed());
            if left.is_zero() {
                return;
            }
            self.before_click(); // from here on
            let asked = Instant::now();
            match self.drawn.as_ref().and_then(|d| d.wait(still.max(pause * 2).min(left))) {
                Some(true) => (still, pause) = (KEYS_STILL, pause.max(asked.elapsed())),
                Some(false) => return,
                None => return self.sleep(drive::after_keys(keys).saturating_sub(ago + start.elapsed())),
            }
        }
    }

    fn type_gap(&self) -> Duration {
        TYPE_GAP
    }

    fn pointer(&mut self) -> Result<(f64, f64), String> {
        self.x.pointer().map(|(x, y)| (x as f64, y as f64))
    }

    fn point_on_target(&mut self, x: f64, y: f64, target: TargetBinding) -> Result<bool, String> {
        let at = self
            .x
            .conn
            .translate_coordinates(self.x.root, self.x.root, x.floor() as i16, y.floor() as i16)
            .map_err(e)?
            .reply()
            .map_err(e)?
            .child;
        Ok(at != x11rb::NONE && self.x.owner_of(at) == Some(target))
    }

    fn keys_on_target(&mut self, target: TargetBinding) -> Result<bool, String> {
        let now = self.x.front()?;
        if self.front == Some((target, now)) {
            return Ok(true);
        }
        let app = |w: Window| (w > 1 && w != self.x.root).then(|| self.x.owner_of(w)).flatten();
        let [active, focus] = now.map(app);
        // Without a window manager only the server knows. The focus may be on
        // a window that is on no list.
        let ours = active.or(focus) == Some(target) && focus.is_none_or(|a| a == target);
        self.front = ours.then_some((target, now));
        Ok(ours)
    }
}

/// XTest input for drive mode only: it moves the user's pointer and goes to
/// the focused window. The rules are in [`crate::drive`].
pub struct XTestInput {
    os: XTest,
    driver: Driver,
}

impl XTestInput {
    /// `posted` is shared with the monitor ([`start_monitor`]).
    pub fn new(x: X11, count: InputCount, posted: Posted) -> Result<XTestInput, String> {
        x.conn
            .extension_information(x11rb::protocol::xtest::X11_EXTENSION_NAME)
            .map_err(e)?
            .ok_or("the X server lacks XTest")?;
        let map = x.key_map()?;
        let (list, lent) = take_list(&x, &map)?;
        Ok(XTestInput {
            os: XTest {
                x,
                count,
                posted,
                map,
                borrowed: Vec::new(),
                lent,
                list,
                line: Vec::new(),
                down: HashMap::new(),
                front: None,
                drawn: Drawn::watch(None),
                keys_from: Instant::now(),
            },
            driver: Driver::default(),
        })
    }
}

impl Input for XTestInput {
    fn name(&self) -> &'static str {
        "xtest"
    }

    fn open(&mut self, name: &str) -> Result<Opened, String> {
        let x = &self.os.x;
        crate::launcher::open(name, &mut |classes| x.bring_forward(classes))
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if mode != Mode::Drive {
            return input::ElementsOnly.post(events, mode, target);
        }
        self.os.front = None;
        self.driver.post(&mut self.os, events, target)?;
        Ok("hid-events")
    }

    fn pointer(&mut self) -> Option<[f64; 2]> {
        let (x, y) = self.os.x.pointer().ok()?;
        Some([x as f64, y as f64])
    }

    fn held(&self) -> Vec<String> {
        self.driver.held()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.driver.release(&mut self.os, false)
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.driver.release(&mut self.os, true)
    }
}

impl Drop for XTestInput {
    fn drop(&mut self) {
        let _ = self.driver.release(&mut self.os, true);
        self.os.give_back();
    }
}

// ------------------------------------------------------------------ monitor

/// The keys that open the Freefall box: Ctrl+Alt+Space.
const OPEN_KEYS: u16 = 0x4 | 0x8;
const SPACE: u32 = 0x20;

/// Call `pressed` each time the user presses [`OPEN_KEYS`] and Space, in any
/// app, until it says false. Err: another program has the keys.
pub fn on_open_keys(mut pressed: impl FnMut() -> bool) -> Result<(), String> {
    let x = X11::connect()?;
    let codes = x.key_map()?.codes(SPACE);
    if codes.is_empty() {
        return Err("this keyboard has no Space key".into());
    }
    for code in codes {
        // With Caps Lock and Num Lock on or off: X11 takes them for other keys.
        for locks in [0, 0x2, 0x10, 0x2 | 0x10] {
            x.conn
                .grab_key(
                    false,
                    x.root,
                    (OPEN_KEYS | locks).into(),
                    code,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                )
                .map_err(e)?
                .check()
                .map_err(|_| "another program already uses Ctrl+Alt+Space".to_string())?;
        }
    }
    loop {
        if let Event::KeyPress(_) = x.conn.wait_for_event().map_err(e)?
            && !pressed()
        {
            return Ok(());
        }
    }
}

/// Start the XInput2 raw-event monitor on its own connection and thread.
/// `posted`: what the agent itself presses, which is not the user's.
pub fn start_monitor(tx: monitor::SignalTx, posted: Posted) -> Result<(), String> {
    let x = X11::connect()?;
    let v = x.conn.xinput_xi_query_version(2, 2).map_err(e)?.reply().map_err(e)?;
    if (v.major_version, v.minor_version) < (2, 0) {
        return Err("the X server lacks XInput 2".into());
    }
    let map = x.key_map()?;
    let codes = |sym: u32| map.codes(sym).into_iter().map(u32::from);
    let escape: Vec<u32> = codes(keysyms::ESCAPE).collect();
    let modifiers: Vec<u32> = keysyms::MODIFIERS.into_iter().flat_map(codes).collect();
    let devices = x
        .conn
        .xinput_xi_query_device(0u16)
        .map_err(e)?
        .reply()
        .map_err(e)?
        .infos;
    let xtest: Vec<u16> = devices
        .iter()
        .filter(|d| monitor::is_xtest_device(&String::from_utf8_lossy(&d.name)))
        .map(|d| d.deviceid)
        .collect();
    let mask = xinput::XIEventMask::RAW_KEY_PRESS
        | xinput::XIEventMask::RAW_KEY_RELEASE
        | xinput::XIEventMask::RAW_BUTTON_PRESS
        | xinput::XIEventMask::RAW_BUTTON_RELEASE
        | xinput::XIEventMask::RAW_MOTION;
    // Raw events are selected on the root for all master devices (id 1).
    x.conn
        .xinput_xi_select_events(
            x.root,
            &[xinput::EventMask {
                deviceid: 1,
                mask: vec![mask],
            }],
        )
        .map_err(e)?
        .check()
        .map_err(e)?;
    std::thread::Builder::new()
        .name("freefall-xi2-monitor".into())
        .spawn(move || {
            let start = Instant::now();
            loop {
                let Ok(event) = x.conn.wait_for_event() else { return };
                let t = start.elapsed().as_secs_f64();
                let raw = match event {
                    Event::XinputRawKeyPress(r) | Event::XinputRawKeyRelease(r) => {
                        Some((r.event_type, r.detail, r.sourceid))
                    }
                    Event::XinputRawButtonPress(r) | Event::XinputRawButtonRelease(r) | Event::XinputRawMotion(r) => {
                        Some((r.event_type, r.detail, r.sourceid))
                    }
                    _ => None,
                };
                let ours = |kind, detail, source| xtest.contains(&source) && posted.is_ours(kind, detail);
                if let Some((kind, detail, source)) = raw
                    && let agent = if ours(kind, detail, source) { &xtest[..] } else { &[] }
                    && let Some(u) = monitor::from_raw(kind, detail, source, &escape, &modifiers, agent, t)
                    && tx.send(monitor::Signal::User(u)).is_err()
                {
                    return; // the session ended
                }
            }
        })
        .map_err(|err| format!("monitor thread: {err}"))?;
    Ok(())
}
