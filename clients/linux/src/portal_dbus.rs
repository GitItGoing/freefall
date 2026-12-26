//! Wayland backends over xdg-desktop-portal (Linux only): ScreenCast capture
//! (frames from PipeWire), RemoteDesktop input for drive mode, and the
//! GlobalShortcuts stop shortcut.
//!
//! Needs a portal backend (GNOME, KDE, wlroots, Hyprland) and, for frames, the
//! `pipewire` feature. No automatic test runs it: what has been tried by hand
//! is in `clients/README.md`.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame, Input, LastJpeg, Opened};
use freefall_client_core::picture::Pixels;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::{DisplayInfo, Mode};
use zbus::blocking::{Connection, MessageIterator};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::drive::{DriveOs, Driver};
use crate::input::{self, Op};
use crate::keysyms;
use crate::legacy_keysyms::layout_keysym;
use crate::monitor;
use crate::pixels::{self, Canvas};
use crate::portal::{self, DESTINATION, OBJECT, Stream};
use crate::restore;
use crate::wayland_keys::{self, Key, Layout, Stroke};

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("portal: {err}")
}

type Options<'a> = HashMap<&'a str, Value<'a>>;

/// One portal session on the session bus (closed when dropped).
pub struct Portal {
    conn: Connection,
    tokens: u32,
    /// While a start's picker steps run: when the user's time is up
    /// (`portal::PICKER_TIMEOUT`, one wait for all of them).
    picker_until: Option<Instant>,
}

/// A portal method call itself (not the user's answer) must not hang.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long any other Response may take (the GlobalShortcuts dialog).
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

impl Portal {
    pub fn connect() -> Result<Portal, String> {
        let conn = zbus::blocking::connection::Builder::session()
            .map_err(e)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .map_err(e)?;
        Ok(Portal {
            conn,
            tokens: 0,
            picker_until: None,
        })
    }

    fn token(&mut self) -> String {
        self.tokens += 1;
        format!("freefall_{}_{}", std::process::id(), self.tokens)
    }

    /// Call a portal method that answers through a Request object, and wait
    /// for its Response (the user may be looking at a dialog).
    fn request<B>(
        &self,
        iface: &str,
        method: &str,
        token: &str,
        body: &B,
    ) -> Result<HashMap<String, OwnedValue>, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let unique = self
            .conn
            .unique_name()
            .ok_or("no unique name on the session bus")?
            .to_string();
        let path = portal::request_path(&unique, token);
        let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&self.conn)
            .destination(DESTINATION)
            .map_err(e)?
            .path(path)
            .map_err(e)?
            .interface("org.freedesktop.portal.Request")
            .map_err(e)?
            .cache_properties(CacheProperties::No)
            .build()
            .map_err(e)?;
        // Subscribe before the call so the Response can not be missed; wait
        // for it on a helper thread so a portal that never answers times out.
        let mut responses = proxy.receive_signal("Response").map_err(e)?;
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("freefall-portal-response".into())
            .spawn(move || {
                let _ = answer.send(responses.next());
            })
            .map_err(|err| format!("portal thread: {err}"))?;
        self.conn
            .call_method(Some(DESTINATION), OBJECT, Some(iface), method, body)
            .map_err(e)?;
        let wait = portal::response_wait(self.picker_until, Instant::now(), RESPONSE_TIMEOUT);
        let msg = portal::wait_response(&answered, wait, method, self.picker_until.is_some()).inspect_err(|_| {
            // Take the dialog away: the run is ending without an answer. No
            // reply is awaited: a portal busy with its picker may answer
            // nothing until the picker closes.
            close_request(&self.conn, proxy.path());
        })?;
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize().map_err(e)?;
        portal::response(code)?;
        Ok(results)
    }

    fn session_handle(results: &HashMap<String, OwnedValue>) -> Result<OwnedObjectPath, String> {
        let v = results.get("session_handle").ok_or("no session handle")?;
        let s: String = match &**v {
            Value::Str(s) => s.to_string(),
            Value::ObjectPath(p) => p.to_string(),
            _ => return Err("bad session handle".into()),
        };
        OwnedObjectPath::try_from(s).map_err(e)
    }

    fn create_session(&mut self, iface: &str) -> Result<OwnedObjectPath, String> {
        let token = self.token();
        let session_token = self.token();
        let mut o = Options::new();
        o.insert("handle_token", Value::from(token.as_str()));
        o.insert("session_handle_token", Value::from(session_token.as_str()));
        let r = self.request(iface, "CreateSession", &token, &(o,))?;
        Self::session_handle(&r)
    }

    /// Start a screencast (and, for drive mode, remote input in the same
    /// session). `private` is the `--private` name in Private mode (a window
    /// source), None for full screen. Shows the compositor's picker unless a
    /// saved restore token for this kind of session still works (public
    /// #2608, `restore`).
    pub fn start(mut self, private: Option<&str>, remote: bool) -> Result<PortalSession, String> {
        let key = restore::Key::new(remote, private);
        let store = restore::store_for(&key);
        let (session, restored) = restore::start_with(store.as_ref(), &key, |token| {
            // The portal may show its picker (always without a saved choice,
            // and when the desktop refuses one): say so before waiting on it.
            println!(
                "{}",
                portal::picker_line(private, remote, token.is_some(), portal::PICKER_TIMEOUT)
            );
            self.start_once(private.is_some(), remote, token)
        })?;
        // A remembered window skips the picker: say which, and how to pick again.
        if let (true, Some(s)) = (restored, &store)
            && let Some(line) = restore::restored_line(&key, s)
        {
            println!("{line}");
        }
        Ok(session)
    }

    /// One try at the whole portal sequence, sending `restore_token` when
    /// given: the session and the new token `Start` returned.
    fn start_once(
        &mut self,
        private: bool,
        remote: bool,
        restore_token: Option<&str>,
    ) -> Result<(PortalSession, Option<String>), String> {
        if remote {
            // Said before any dialog. Other errors are left to the calls that follow.
            let asked = self.conn.call_method(
                Some(DESTINATION),
                OBJECT,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(RD, "version"),
            );
            if let Err(err) = asked
                && portal::no_such_interface(&err.to_string())
            {
                return Err(format!("{}: {err}", portal::NO_REMOTE_DESKTOP));
            }
        }
        let session = self.create_session(if remote { RD } else { SC })?;
        self.picker_until = Some(Instant::now() + portal::PICKER_TIMEOUT);
        let started = self.select_and_start(&session, private, remote, restore_token);
        self.picker_until = None;
        if started.is_err() {
            // A session left open would keep its grant (and an indicator).
            close_session(&self.conn, &session);
        }
        let (stream, fd, new_token) = started?;
        Ok((
            PortalSession {
                conn: self.conn.clone(),
                handle: session,
                stream,
                fd: Some(fd),
            },
            new_token,
        ))
    }

    fn select_and_start(
        &mut self,
        session: &OwnedObjectPath,
        private: bool,
        remote: bool,
        restore_token: Option<&str>,
    ) -> Result<(Stream, OwnedFd, Option<String>), String> {
        let handle = ObjectPath::from(session);
        if remote {
            let token = self.token();
            let mut o = Options::new();
            o.insert("handle_token", Value::from(token.as_str()));
            o.insert("types", Value::from(portal::DEVICE_KEYBOARD | portal::DEVICE_POINTER));
            add_restore(&mut o, remote, restore::Step::SelectDevices, restore_token);
            self.request(RD, "SelectDevices", &token, &(&handle, o))?;
        }
        // Ask for the embedded cursor only where the portal offers it, and
        // ask once: a second SelectSources after a cancelled one answers
        // "Invalid session", which hid the user's no.
        let modes = self
            .conn
            .call_method(
                Some(DESTINATION),
                OBJECT,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(SC, "AvailableCursorModes"),
            )
            .ok()
            .and_then(|reply| reply.body().deserialize::<OwnedValue>().ok())
            .and_then(|value| u32::try_from(value).ok());
        let token = self.token();
        let o = source_options(&token, private, modes, remote, restore_token);
        self.request(SC, "SelectSources", &token, &(&handle, o))?;
        let token = self.token();
        let mut o = Options::new();
        o.insert("handle_token", Value::from(token.as_str()));
        let results = self.request(if remote { RD } else { SC }, "Start", &token, &(&handle, "", o))?;
        let streams = results.get("streams").map(|v| parse_streams(v)).unwrap_or_default();
        let stream = streams.into_iter().next().ok_or("the portal started no stream")?;
        if private {
            portal::validate_private_source(&stream)?;
        }
        if remote {
            portal::validate_devices(results.get("devices").and_then(|v| match &**v {
                Value::U32(n) => Some(*n),
                _ => None,
            }))?;
        }
        let new_token = results.get("restore_token").and_then(|v| match &**v {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        });
        let fd: OwnedFd = self
            .conn
            .call_method(
                Some(DESTINATION),
                OBJECT,
                Some(SC),
                "OpenPipeWireRemote",
                &(&handle, Options::new()),
            )
            .map_err(e)?
            .body()
            .deserialize()
            .map_err(e)?;
        Ok((stream, fd, new_token))
    }
}

/// SelectSources options. `cursor_modes` is the portal's
/// `AvailableCursorModes`, None when it does not say (ScreenCast version 1).
fn source_options<'a>(
    token: &'a str,
    private: bool,
    cursor_modes: Option<u32>,
    remote: bool,
    restore_token: Option<&str>,
) -> Options<'a> {
    let mut o = Options::new();
    o.insert("handle_token", Value::from(token));
    o.insert("types", Value::from(portal::source_type(private)));
    o.insert("multiple", Value::from(false));
    if cursor_modes.is_some_and(|m| m & portal::CURSOR_EMBEDDED != 0) {
        o.insert("cursor_mode", Value::from(portal::CURSOR_EMBEDDED));
    }
    add_restore(&mut o, remote, restore::Step::SelectSources, restore_token);
    o
}

const SC: &str = "org.freedesktop.portal.ScreenCast";
const RD: &str = "org.freedesktop.portal.RemoteDesktop";

/// `persist_mode` and the saved `restore_token`, on the call `restore`
/// says this kind of session is remembered on.
fn add_restore(o: &mut Options<'_>, remote: bool, step: restore::Step, token: Option<&str>) {
    for (k, v) in restore::options(remote, step, token) {
        let v = match v {
            restore::Opt::U32(n) => Value::from(n),
            restore::Opt::Str(s) => Value::from(s),
        };
        o.insert(k, v);
    }
}

/// Request.Close on `path`, sent without waiting for a reply.
fn close_request(conn: &Connection, path: &ObjectPath<'_>) {
    let msg = zbus::message::Message::method_call(path.clone(), "Close")
        .and_then(|b| b.destination(DESTINATION))
        .and_then(|b| b.interface("org.freedesktop.portal.Request"))
        .and_then(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
        .and_then(|b| b.build(&()));
    if let Err(err) = msg.and_then(|msg| conn.send(&msg)) {
        eprintln!("note: the desktop's dialog could not be closed: {err}");
    }
}

fn close_session(conn: &Connection, handle: &OwnedObjectPath) {
    let _ = conn.call_method(
        Some(DESTINATION),
        handle,
        Some("org.freedesktop.portal.Session"),
        "Close",
        &(),
    );
}

fn parse_streams(v: &Value) -> Vec<Stream> {
    let v = if let Value::Value(inner) = v { &**inner } else { v };
    let Value::Array(items) = v else { return Vec::new() };
    let mut out = Vec::new();
    for item in items.iter() {
        let item = if let Value::Value(inner) = item { &**inner } else { item };
        let Value::Structure(s) = item else { continue };
        let (Some(Value::U32(node)), Some(Value::Dict(props))) = (s.fields().first(), s.fields().get(1)) else {
            continue;
        };
        let mut stream = Stream {
            node: *node,
            ..Default::default()
        };
        for (k, val) in props.iter() {
            let val = if let Value::Value(inner) = val { &**inner } else { val };
            let pair = |v: &Value| match v {
                Value::Structure(p) => match p.fields() {
                    [Value::I32(a), Value::I32(b)] => Some([*a, *b]),
                    _ => None,
                },
                _ => None,
            };
            match (k, val) {
                (Value::Str(k), v) if k.as_str() == "position" => stream.position = pair(v),
                (Value::Str(k), v) if k.as_str() == "size" => stream.size = pair(v),
                (Value::Str(k), Value::U32(t)) if k.as_str() == "source_type" => stream.source_type = Some(*t),
                (Value::Str(k), Value::U64(n)) if k.as_str() == "pipewire-serial" => stream.serial = Some(*n),
                _ => {}
            }
        }
        out.push(stream);
    }
    out
}

/// BindShortcuts results: `shortcuts` is `a(sa{sv})`; each id with its
/// `trigger_description` (empty when the compositor gives none).
fn parse_shortcuts(v: &Value) -> Vec<(String, String)> {
    let v = if let Value::Value(inner) = v { &**inner } else { v };
    let Value::Array(items) = v else { return Vec::new() };
    let mut out = Vec::new();
    for item in items.iter() {
        let item = if let Value::Value(inner) = item { &**inner } else { item };
        let Value::Structure(s) = item else { continue };
        let (Some(Value::Str(id)), Some(Value::Dict(props))) = (s.fields().first(), s.fields().get(1)) else {
            continue;
        };
        let mut trigger = String::new();
        for (k, val) in props.iter() {
            let val = if let Value::Value(inner) = val { &**inner } else { val };
            if let (Value::Str(k), Value::Str(t)) = (k, val)
                && k.as_str() == "trigger_description"
            {
                trigger = t.to_string();
            }
        }
        out.push((id.to_string(), trigger));
    }
    out
}

/// A started screencast (and remote desktop) session.
pub struct PortalSession {
    conn: Connection,
    handle: OwnedObjectPath,
    pub stream: Stream,
    /// The PipeWire remote; taken by the frame source.
    pub fd: Option<OwnedFd>,
}

impl PortalSession {
    fn notify<B>(&self, method: &str, body: &B) -> Result<(), String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .call_method(
                Some(DESTINATION),
                OBJECT,
                Some("org.freedesktop.portal.RemoteDesktop"),
                method,
                body,
            )
            .map(|_| ())
            .map_err(e)
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        close_session(&self.conn, &self.handle);
    }
}

// ------------------------------------------------------------------ frames

pub use crate::frames::RawFrame;

/// Frames of the portal stream. There is no way to read the newest frame
/// without waiting: in Private mode the source holds only drawn frames, and
/// [`FrameSource::wait_frame`] is the one way pixels come out.
pub trait FrameSource {
    fn latest_size(&self) -> Result<Option<[u32; 2]>, String>;
    fn wait_frame(&self, timeout: Duration) -> Result<RawFrame, String>;
}

/// Capture over a portal stream.
pub struct PortalCapture {
    session: Rc<PortalSession>,
    frames: Box<dyn FrameSource>,
    /// Private mode: the app instance the user picked the window for.
    target: Option<TargetBinding>,
    /// Last known valid frame dimensions, so `display_bounds` remains defined
    /// during a resize or after stream termination and `grab` surfaces the real
    /// stream error instead of `"unknown display"`.
    last_size: [u32; 2],
    /// Frame snapshot captured by [`Capture::refresh`] so `display_bounds`,
    /// `windows`, and `grab` all observe the same frame dimensions in one cycle.
    pending: Option<Result<RawFrame, String>>,
    last: LastJpeg<Canvas>,
}

impl PortalCapture {
    /// Wait for the stream's first valid frame so display dimensions and scale
    /// are known before the session starts.
    pub fn new(
        session: Rc<PortalSession>,
        frames: Box<dyn FrameSource>,
        target: Option<TargetBinding>,
    ) -> Result<Self, String> {
        let first = frames.wait_frame(portal::FIRST_FRAME_TIMEOUT)?;
        Ok(PortalCapture {
            session,
            frames,
            target,
            last_size: [first.width, first.height],
            pending: None,
            last: LastJpeg::default(),
        })
    }

    fn frame_size(&self) -> [u32; 2] {
        if let Some(Ok(ref f)) = self.pending {
            return [f.width, f.height];
        }
        self.frames.latest_size().ok().flatten().unwrap_or(self.last_size)
    }

    fn bounds_for(&self, size: [u32; 2]) -> Option<[f64; 4]> {
        let b = self.session.stream.bounds(Some(size))?;
        // A window stream is its own display: origin at 0,0.
        Some(if self.target.is_some() {
            [0.0, 0.0, b[2], b[3]]
        } else {
            b
        })
    }

    fn bounds(&self) -> Option<[f64; 4]> {
        self.bounds_for(self.frame_size())
    }
}

impl PortalCapture {
    /// The frame before its JPEG.
    fn picture(&mut self, plan: &CapturePlan) -> Result<(Canvas, Option<TargetBinding>), String> {
        let f = match self.pending.take() {
            Some(res) => res?,
            None => self.frames.wait_frame(portal::REFRESH_FRAME_TIMEOUT)?,
        };
        // Private mode, second check after the frame source's own: never send
        // the picked window while it is undrawn (all black).
        if self.target.is_some() && !pixels::is_drawn(&f.data, f.width, f.height, f.stride) {
            return Err(crate::frames::Skip::Undrawn.explain().into());
        }
        self.last_size = [f.width, f.height];
        let bounds = self.bounds_for([f.width, f.height]).ok_or("unknown stream size")?;
        let rgb = pixels::to_rgb(&f.data, f.width, f.height, f.stride, f.format)?;
        let full = Canvas {
            width: f.width,
            height: f.height,
            rgb,
        };
        // The plan's region in buffer pixels (HiDPI buffers are larger than points).
        let region = [
            plan.region[0] - bounds[0],
            plan.region[1] - bounds[1],
            plan.region[2],
            plan.region[3],
        ];
        let r = pixels::to_canvas(region, [0.0, 0.0, bounds[2], bounds[3]], [f.width, f.height]);
        let mut canvas = Canvas::black(r[2].max(1) as u32, r[3].max(1) as u32);
        canvas.paste(&full.rgb, full.width, full.height, -r[0], -r[1], [0, 0, r[2], r[3]]);
        let owner = match (plan.keep.is_some(), self.target) {
            (false, _) => None,
            // The compositor streams only the picked window.
            (true, Some(t)) if self.session.stream.source_type == Some(portal::SOURCE_WINDOW) => Some(t),
            (true, _) => return Err("Private mode without a window stream".into()),
        };
        Ok((canvas.fit_width(pixels::frame_width()), owner))
    }
}

impl Capture for PortalCapture {
    fn processor_waits(&self) -> Option<std::time::Duration> {
        crate::proc::processor_waits()
    }

    fn refresh(&mut self) {
        let next = self.frames.wait_frame(portal::REFRESH_FRAME_TIMEOUT);
        if let Ok(ref frame) = next {
            self.last_size = [frame.width, frame.height];
        }
        self.pending = Some(next);
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        let size = self.frame_size();
        let Some(b) = self.bounds_for(size) else {
            return Vec::new();
        };
        let scale = size[0] as f64 / b[2];
        vec![DisplayInfo {
            id: 1,
            width_pt: b[2],
            height_pt: b[3],
            scale,
            origin: [b[0], b[1]],
        }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == 1).then(|| self.bounds()).flatten()
    }

    fn windows(&self) -> Vec<WindowInfo> {
        match self.target {
            Some(t) => portal::private_window(&self.session.stream, t, Some(self.frame_size())),
            None => Vec::new(),
        }
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let (canvas, owner) = self.picture(plan)?;
        Ok(Frame {
            width: canvas.width,
            height: canvas.height,
            jpeg: self.last.of(canvas, |c| c.jpeg(pixels::JPEG_QUALITY))?,
            owner,
        })
    }

    fn grab_pixels(
        &mut self,
        _display: u32,
        plan: &CapturePlan,
    ) -> Result<Option<(Pixels, Option<TargetBinding>)>, String> {
        let (canvas, owner) = self.picture(plan)?;
        Ok(canvas.pixels().map(|p| (p, owner)))
    }
}

// ------------------------------------------------------------------ drive-mode input

/// The RemoteDesktop portal behind the drive rules. A Wayland client can not
/// ask which keys are down, where the pointer is or which window has the
/// keyboard, so Private mode has no drive here (`lib.rs` refuses it).
struct Remote {
    session: Rc<PortalSession>,
    count: monitor::InputCount,
    /// Where the last move went.
    at: (f64, f64),
    /// The keyboard layouts, read for every line that types; None: unknown.
    layout: Option<Layout>,
    /// The keys that are down, and how each went out.
    down: Vec<(u32, Key)>,
}

impl Remote {
    /// How `sym` goes out now. A shortcut goes by the key's place where that
    /// is safe; without a known layout everything goes as it is.
    fn stroke(&self, sym: u32) -> Result<Stroke, String> {
        let Some(layout) = &self.layout else {
            return Ok(Key::Keysym(layout_keysym(sym)).into());
        };
        let shortcut = |k: &u32| keysyms::is_modifier(*k) && !matches!(k, 0xffe1 | 0xffe2);
        if self.down.iter().any(|(k, _)| shortcut(k))
            && let Some(key) = layout.shortcut(sym)
        {
            return Ok(key.into());
        }
        layout.stroke(sym).ok_or_else(|| wayland_keys::NOT_ON_LAYOUT.into())
    }

    fn key(&self, key: Key, press: bool) -> Result<(), String> {
        let handle = ObjectPath::from(&self.session.handle);
        let send = |method: &str, key: i32| {
            self.session
                .notify(method, &(&handle, Options::new(), key, press as u32))
        };
        match key {
            // The compositor looks for the key that has this keysym in the
            // active layout, and says nothing when there is none.
            Key::Keysym(sym) => send("NotifyKeyboardKeysym", sym as i32),
            Key::Place(code, hold) => {
                if press {
                    hold.iter()
                        .flatten()
                        .try_for_each(|m| send("NotifyKeyboardKeycode", *m))?;
                    return send("NotifyKeyboardKeycode", code);
                }
                // Each one is let go, also when another fails.
                let up = send("NotifyKeyboardKeycode", code);
                let ups = hold.iter().flatten().map(|m| send("NotifyKeyboardKeycode", *m));
                ups.fold(up, Result::and)
            }
        }
    }

    fn press(&mut self, sym: u32) -> Result<(), String> {
        let stroke = self.stroke(sym)?;
        if let Some(accent) = stroke.accent {
            let down = self.key(accent, true);
            self.key(accent, false).and(down)?;
        }
        // Known before it goes out, so a press that fails is let go.
        self.down.push((sym, stroke.key));
        self.key(stroke.key, true)
    }

    fn release(&mut self, sym: u32) -> Result<(), String> {
        // As it went down, whatever the layout says by now.
        let at = self.down.iter().rposition(|(k, _)| *k == sym);
        let key = at.map_or(Key::Keysym(layout_keysym(sym)), |i| self.down[i].1);
        self.key(key, false)?;
        if let Some(i) = at {
            self.down.remove(i);
        }
        Ok(())
    }
}

impl DriveOs for Remote {
    fn send(&mut self, op: &Op) -> Result<(), String> {
        let s = &self.session;
        let handle = ObjectPath::from(&s.handle);
        match op {
            Op::Motion { x, y } => {
                // Relative to the stream's own origin.
                let origin = s.stream.position.unwrap_or([0, 0]);
                s.notify(
                    "NotifyPointerMotionAbsolute",
                    &(
                        &handle,
                        Options::new(),
                        s.stream.node,
                        x - origin[0] as f64,
                        y - origin[1] as f64,
                    ),
                )?;
                self.at = (*x, *y);
                Ok(())
            }
            Op::Button { button, press } => s.notify(
                "NotifyPointerButton",
                &(&handle, Options::new(), keysyms::evdev_button(*button), *press as u32),
            ),
            Op::Scroll { x_button, count } => {
                let axis: u32 = if *x_button >= 6 { 1 } else { 0 };
                let steps = if *x_button == 4 || *x_button == 6 {
                    -(*count as i32)
                } else {
                    *count as i32
                };
                s.notify("NotifyPointerAxisDiscrete", &(&handle, Options::new(), axis, steps))
            }
            Op::Key { keysym, press: true } => self.press(*keysym),
            Op::Key { keysym, press: false } => self.release(*keysym),
            Op::Sleep { .. } => Ok(()),
        }
    }

    /// Every notify waits for the portal's reply, so nothing is in flight.
    fn sync(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn user_holds_modifier(&mut self, _agent: &[u32]) -> Result<bool, String> {
        Ok(false)
    }

    /// Before anything goes out: a character that no key types is an error,
    /// not a gap in the text.
    fn prepare(&mut self, wanted: &[u32]) -> Result<(), String> {
        if !wanted.iter().any(|k| keysyms::keysym_char(*k).is_some()) {
            return Ok(());
        }
        self.layout = wayland_keys::read();
        let missing = |l: &Layout| wanted.iter().filter(|k| l.stroke(**k).is_none()).count();
        match self.layout.as_ref().map_or(0, missing) {
            0 => Ok(()),
            n => Err(format!(
                "{} ({n} of them, such as an emoji, a curly quote or another alphabet)",
                wayland_keys::NOT_ON_LAYOUT
            )),
        }
    }

    fn user_input(&self) -> u64 {
        self.count.get()
    }

    fn pointer(&mut self) -> Result<(f64, f64), String> {
        Ok(self.at)
    }

    fn point_on_target(&mut self, _x: f64, _y: f64, _t: TargetBinding) -> Result<bool, String> {
        Ok(false)
    }

    fn keys_on_target(&mut self, _t: TargetBinding) -> Result<bool, String> {
        Ok(false)
    }
}

/// RemoteDesktop portal input for drive mode (the user allowed it in the
/// compositor's dialog). The rules are in [`crate::drive`].
pub struct RemoteInput {
    os: Remote,
    driver: Driver,
}

impl RemoteInput {
    pub fn new(session: Rc<PortalSession>, count: monitor::InputCount) -> Self {
        RemoteInput {
            os: Remote {
                session,
                count,
                at: (0.0, 0.0),
                layout: None,
                down: Vec::new(),
            },
            driver: Driver::default(),
        }
    }
}

impl Input for RemoteInput {
    fn name(&self) -> &'static str {
        "portal-remote-desktop"
    }

    fn open(&mut self, name: &str) -> Result<Opened, String> {
        // Wayland lets no client list or raise the windows of other apps.
        crate::launcher::open(name, &mut |_| false)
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
        self.driver.post(&mut self.os, events, target)?;
        Ok("hid-events")
    }

    fn pointer(&mut self) -> Option<[f64; 2]> {
        Some([self.os.at.0, self.os.at.1])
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

impl Drop for RemoteInput {
    fn drop(&mut self) {
        let _ = self.driver.release(&mut self.os, true);
    }
}

// ------------------------------------------------------------------ stop shortcut

const GS: &str = "org.freedesktop.portal.GlobalShortcuts";
const SESSION: &str = "org.freedesktop.portal.Session";
const REQUEST: &str = "org.freedesktop.portal.Request";
const BUS: &str = "org.freedesktop.DBus";

/// What a bus message means for the stop shortcut.
#[derive(Debug, Clone, PartialEq)]
enum ShortcutEvent {
    /// The user pressed it.
    Pressed,
    /// It can no longer stop anything, and why.
    Lost(String),
}

/// Reads the shortcut connection's messages: presses of our shortcut, and
/// everything that ends it (public #1684).
struct ShortcutWatch {
    /// The portal's unique bus name: a signal counts only from it.
    owner: String,
    session: OwnedObjectPath,
    /// The BindShortcuts request, and whether the portal answered it.
    request: String,
    answered: bool,
    gnome: bool,
}

impl ShortcutWatch {
    /// Queue the signals. Called before BindShortcuts, so a press or a loss
    /// right after binding cannot be missed.
    fn subscribe(&self, conn: &Connection) -> zbus::Result<MessageIterator> {
        use zbus::{MatchRule, message::Type};
        let messages = MessageIterator::from(conn);
        let bus = zbus::blocking::fdo::DBusProxy::new(conn)?;
        let signal = || MatchRule::builder().msg_type(Type::Signal);
        bus.add_match_rule(
            signal()
                .sender(BUS)?
                .interface(BUS)?
                .member("NameOwnerChanged")?
                .add_arg(DESTINATION)?
                .build(),
        )?;
        let portal = || signal().sender(self.owner.as_str());
        bus.add_match_rule(portal()?.path(OBJECT)?.interface(GS)?.build())?;
        bus.add_match_rule(
            portal()?
                .path(self.session.as_str())?
                .interface(SESSION)?
                .member("Closed")?
                .build(),
        )?;
        Ok(messages)
    }

    fn read(&mut self, msg: &zbus::Message) -> Option<ShortcutEvent> {
        if msg.message_type() != zbus::message::Type::Signal {
            return None;
        }
        let h = msg.header();
        let (sender, interface, member, path) = (h.sender()?, h.interface()?, h.member()?, h.path()?);
        let body = msg.body();
        if (sender.as_str(), interface.as_str(), member.as_str()) == (BUS, BUS, "NameOwnerChanged") {
            let (name, old, _new) = body.deserialize::<(&str, &str, &str)>().ok()?;
            return (name == DESTINATION && old == self.owner)
                .then(|| ShortcutEvent::Lost("the desktop portal ended or restarted".into()));
        }
        if sender.as_str() != self.owner {
            return None;
        }
        match (interface.as_str(), member.as_str(), path.as_str()) {
            (REQUEST, "Response", p) if p == self.request => {
                self.answered = true;
                None
            }
            (SESSION, "Closed", p) if p == self.session.as_str() => {
                Some(ShortcutEvent::Lost("the desktop closed the shortcut session".into()))
            }
            (GS, "Activated", OBJECT) => {
                let (handle, id, _ts, _o) = body
                    .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
                    .ok()?;
                (handle == self.session && monitor::shortcut_activated(&id).is_some()).then_some(ShortcutEvent::Pressed)
            }
            // While the binding dialog is open its answer decides, not the
            // changes on the way to it.
            (GS, "ShortcutsChanged", OBJECT) if self.answered => {
                let changed = body.deserialize::<(OwnedObjectPath, Vec<(String, HashMap<String, OwnedValue>)>)>();
                let Ok((handle, shortcuts)) = changed else {
                    return Some(ShortcutEvent::Lost("the desktop sent an unreadable change".into()));
                };
                if handle != self.session {
                    return None;
                }
                let shortcuts: Vec<(String, String)> = shortcuts
                    .into_iter()
                    .map(|(id, props)| {
                        let trigger = match props.get("trigger_description").map(|v| &**v) {
                            Some(Value::Str(t)) => t.to_string(),
                            _ => String::new(),
                        };
                        (id, trigger)
                    })
                    .collect();
                monitor::bound_trigger(&shortcuts, self.gnome)
                    .err()
                    .map(ShortcutEvent::Lost)
            }
            _ => None,
        }
    }

    /// Send presses until the shortcut is lost or the connection ends. Then
    /// the sender drops, which ChannelMonitor reports as one stop. `bound` is
    /// false when binding failed and the connection was closed on purpose.
    fn run(mut self, messages: MessageIterator, tx: monitor::SignalTx, bound: &AtomicBool) {
        let mut why = "the session bus connection ended".to_string();
        for message in messages {
            let event = match message {
                Ok(msg) => self.read(&msg),
                Err(err) => Some(ShortcutEvent::Lost(e(err))),
            };
            match event {
                None => {}
                Some(ShortcutEvent::Pressed) => {
                    if tx.send(monitor::Signal::Stop).is_err() {
                        return;
                    }
                }
                Some(ShortcutEvent::Lost(reason)) => {
                    why = reason;
                    break;
                }
            }
        }
        if bound.load(Ordering::SeqCst) {
            eprintln!("the stop shortcut no longer works, so the run stops: {why}");
        }
    }
}

/// Bind the stop shortcut through the GlobalShortcuts portal and report its
/// activations from a thread: the keys the compositor bound. Fails when the
/// portal backend lacks it or binds no keys. A shortcut lost later (removed,
/// left without keys, its session closed, the portal gone) stops the run.
pub fn start_shortcut_monitor(tx: monitor::SignalTx) -> Result<String, String> {
    let mut p = Portal::connect()?;
    // An unsandboxed client must name an app id on the bus before it can bind
    // GlobalShortcuts; GNOME refuses with "An app id is required" (public
    // #906). Registering must be the connection's first portal call, and it
    // is best-effort: older portals have no Registry (monitor::bind_error).
    let app_id = monitor::app_id(std::env::var("FREEFALL_APP_ID").ok());
    let registered = p
        .conn
        .call_method(
            Some(DESTINATION),
            OBJECT,
            Some("org.freedesktop.host.portal.Registry"),
            "Register",
            &(app_id.as_str(), Options::new()),
        )
        .map(|_| ())
        .map_err(e);
    let gnome = monitor::is_gnome(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
    let session = p.create_session(GS)?;
    let token = p.token();
    let owner = zbus::blocking::fdo::DBusProxy::new(&p.conn)
        .and_then(|bus| Ok(bus.get_name_owner(DESTINATION.try_into()?)?.to_string()))
        .map_err(e)?;
    let unique = p.conn.unique_name().ok_or("no unique name on the session bus")?;
    let watch = ShortcutWatch {
        owner,
        session: session.clone(),
        request: portal::request_path(unique, &token),
        answered: false,
        gnome,
    };
    let messages = watch.subscribe(&p.conn).map_err(e)?;
    // The thread starts before BindShortcuts: the message queue is bounded,
    // and an unread one would hold up the answer while the dialog is open.
    // The iterator keeps the connection, and so the session, open.
    let bound = Arc::new(AtomicBool::new(false));
    let running = bound.clone();
    std::thread::Builder::new()
        .name("freefall-stop-shortcut".into())
        .spawn(move || watch.run(messages, tx, &running))
        .map_err(|err| format!("shortcut thread: {err}"))?;
    let mut o = Options::new();
    o.insert("handle_token", Value::from(token.as_str()));
    let mut props: HashMap<&str, Value> = HashMap::new();
    props.insert("description", Value::from("Stop Freefall (everything it is doing)"));
    props.insert("preferred_trigger", Value::from(monitor::stop_shortcut_trigger(gnome)));
    let shortcuts = vec![(monitor::STOP_SHORTCUT_ID, props)];
    let keys = p
        .request(
            GS,
            "BindShortcuts",
            &token,
            &(ObjectPath::from(&session), shortcuts, "", o),
        )
        // Only a shortcut the compositor bound to real keys can stop the agent.
        .and_then(|results| {
            let shortcuts = results.get("shortcuts").map(|v| parse_shortcuts(v)).unwrap_or_default();
            monitor::bound_trigger(&shortcuts, gnome)
        });
    match keys {
        Ok(keys) => {
            bound.store(true, Ordering::SeqCst);
            Ok(keys)
        }
        Err(err) => {
            // Ends the thread, which would otherwise wait for signals forever.
            let _ = p.conn.close();
            Err(monitor::bind_error(err, &app_id, &registered))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Message;

    const OWNER: &str = ":1.42";
    const HERE: &str = "/org/freedesktop/portal/desktop/session/test/here";
    const OTHER: &str = "/org/freedesktop/portal/desktop/session/test/other";
    const BIND: &str = "/org/freedesktop/portal/desktop/request/1_7/bind";

    fn watch(gnome: bool) -> ShortcutWatch {
        ShortcutWatch {
            owner: OWNER.into(),
            session: OwnedObjectPath::try_from(HERE).unwrap(),
            request: BIND.into(),
            answered: true,
            gnome,
        }
    }

    fn signal<B>(sender: &str, path: &str, interface: &str, member: &str, body: &B) -> Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        Message::signal(path, interface, member)
            .unwrap()
            .sender(sender)
            .unwrap()
            .build(body)
            .unwrap()
    }

    fn changed(path: &str, trigger: Option<&str>) -> Message {
        let mut shortcuts = Vec::new();
        if let Some(t) = trigger {
            let props = HashMap::from([("trigger_description", Value::from(t))]);
            shortcuts.push((monitor::STOP_SHORTCUT_ID, props));
        }
        let body = (ObjectPath::try_from(path).unwrap(), shortcuts);
        signal(OWNER, OBJECT, GS, "ShortcutsChanged", &body)
    }

    fn lost(event: Option<ShortcutEvent>) -> bool {
        matches!(event, Some(ShortcutEvent::Lost(_)))
    }

    #[test]
    fn a_change_must_leave_the_stop_shortcut_with_keys() {
        let mut w = watch(false);
        assert!(lost(w.read(&changed(HERE, None))), "removed");
        assert!(lost(w.read(&changed(HERE, Some(" ")))), "no keys");
        assert_eq!(w.read(&changed(HERE, Some("Ctrl+Alt+X"))), None, "other keys");
        assert_eq!(w.read(&changed(OTHER, None)), None, "another session");
        let unreadable = signal(OWNER, OBJECT, GS, "ShortcutsChanged", &("nonsense",));
        assert!(lost(w.read(&unreadable)), "cannot be checked");
    }

    #[test]
    fn a_change_to_super_escape_loses_the_shortcut_on_gnome_only() {
        let dead = changed(HERE, Some("Press <Super>Escape"));
        assert!(lost(watch(true).read(&dead)));
        assert_eq!(watch(false).read(&dead), None);
        let live = changed(HERE, Some("Press <Control><Super>Escape"));
        assert_eq!(watch(true).read(&live), None);
    }

    #[test]
    fn a_change_during_the_binding_dialog_waits_for_its_answer() {
        let mut w = watch(false);
        w.answered = false;
        assert_eq!(w.read(&changed(HERE, None)), None);
        let response = |path: &str| signal(OWNER, path, REQUEST, "Response", &(0u32, Options::new()));
        assert_eq!(w.read(&response(OTHER)), None);
        assert_eq!(w.read(&changed(HERE, None)), None, "not our request");
        assert_eq!(w.read(&response(BIND)), None);
        assert!(lost(w.read(&changed(HERE, None))));
    }

    #[test]
    fn only_our_shortcut_and_session_count() {
        let mut w = watch(false);
        let activated = |sender: &str, path: &str, id: &str| {
            let body = (ObjectPath::try_from(path).unwrap(), id, 1u64, Options::new());
            signal(sender, OBJECT, GS, "Activated", &body)
        };
        let ours = activated(OWNER, HERE, monitor::STOP_SHORTCUT_ID);
        assert_eq!(w.read(&ours), Some(ShortcutEvent::Pressed));
        assert_eq!(w.read(&activated(OWNER, HERE, "other")), None);
        assert_eq!(w.read(&activated(OWNER, OTHER, monitor::STOP_SHORTCUT_ID)), None);
        assert_eq!(w.read(&activated(":1.77", HERE, monitor::STOP_SHORTCUT_ID)), None);

        let closed = |sender: &str, path: &str| signal(sender, path, SESSION, "Closed", &(Options::new(),));
        assert!(lost(w.read(&closed(OWNER, HERE))));
        assert_eq!(w.read(&closed(OWNER, OTHER)), None);
        assert_eq!(w.read(&closed(":1.77", HERE)), None);
    }

    #[test]
    fn a_portal_that_ends_or_restarts_loses_the_shortcut() {
        let mut w = watch(false);
        let mut change = |name: &str, old: &str, new: &str| {
            let msg = signal(BUS, "/org/freedesktop/DBus", BUS, "NameOwnerChanged", &(name, old, new));
            lost(w.read(&msg))
        };
        assert!(change(DESTINATION, OWNER, ""));
        assert!(change(DESTINATION, OWNER, ":1.12"));
        assert!(!change(DESTINATION, "", OWNER));
        assert!(!change("org.example.Other", OWNER, ""));
    }

    #[test]
    fn select_sources_only_requests_an_advertised_embedded_cursor() {
        // Missing on ScreenCast v1, none, hidden only, or hidden and metadata.
        for modes in [None, Some(0), Some(1), Some(1 | 4)] {
            let options = source_options("token", true, modes, false, Some("saved"));
            assert_eq!(options["restore_token"], Value::from("saved"));
            assert!(!options.contains_key("cursor_mode"));
            assert_eq!(options["types"], Value::from(portal::SOURCE_WINDOW));
            assert_eq!(options["multiple"], Value::from(false));
        }
        let options = source_options("token", false, Some(1 | 2 | 4), true, Some("saved"));
        assert!(!options.contains_key("restore_token")); // Remote restores on SelectDevices.
        assert_eq!(options["cursor_mode"], Value::from(portal::CURSOR_EMBEDDED));
        assert_eq!(options["types"], Value::from(portal::SOURCE_MONITOR));
    }

    fn streams(props: HashMap<&'static str, Value<'static>>) -> Vec<Stream> {
        parse_streams(&Value::Value(Box::new(Value::from(vec![(99u32, props)]))))
    }

    #[test]
    fn a_stream_keeps_its_pipewire_serial() {
        let props = HashMap::from([
            ("source_type", Value::from(portal::SOURCE_MONITOR)),
            ("pipewire-serial", Value::from(4242u64)),
        ]);
        let want = Stream {
            node: 99,
            source_type: Some(portal::SOURCE_MONITOR),
            serial: Some(4242),
            ..Default::default()
        };
        assert_eq!(streams(props), vec![want]);
    }

    #[test]
    fn a_stream_without_a_serial_still_parses() {
        let props = HashMap::from([("size", Value::from((1920i32, 1080i32)))]);
        let want = Stream {
            node: 99,
            size: Some([1920, 1080]),
            ..Default::default()
        };
        assert_eq!(streams(props), vec![want]);
    }
}
