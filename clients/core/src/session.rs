//! One client session with the brain: send frames and element tables, run the
//! brain's commands in the session's mode, answer questions and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, a question is a no unless a
//! `Confirmer` asks the user, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, Confirmer, Frame};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::owner;
use crate::picture::Pixels;
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, Decision, InputArbiter, UserEvent, UserEventKind};
use crate::transport::{Incoming, Transport};
use crate::typed::without_typed_text;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// The token the launcher started the brain with. Set: `start` sends
    /// the owner proof and fails unless the brain proves the same token, so
    /// nothing is captured for a program that only holds the port.
    pub owner_token: Option<String>,
    /// Black out password manager windows in every frame (on by default;
    /// `--show-password-managers` turns it off).
    pub hide_password_managers: bool,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            platform: platform_of(client_name).map(str::to_string),
            owner_token: None,
            hide_password_managers: true,
        }
    }
}

/// The result of a line that the user's own input or a stop kept back.
const INTERRUPTED: &str = "bad_command: interrupted by the user";

/// `start` with an owner token, when the brain did not prove it holds it.
pub const NOT_OURS: &str = "brain not verified: the program at the brain's address did not prove it is the brain \
     this launch started, so nothing was sent. Another program may hold the port; close Freefall and start it again";

/// The brain's close reason when it serves only the app that started it
/// (in the brain's server/__init__.py).
const OWNER_ONLY_REASON: &str = "serves only the app that started it";

/// Said instead of a bare close when another Freefall's brain holds the port.
pub const ANOTHER_FREEFALL: &str = "another Freefall is running, and its brain serves only the Freefall that started it, \
     so this run sent nothing. Close that Freefall first (on Windows, the \"Freefall brain\" window on the taskbar), \
     then start Freefall again";

fn closed(reason: Option<String>) -> String {
    match reason {
        Some(r) => format!("brain closed the session: {r}"),
        None => "brain closed the session".into(),
    }
}

/// A session refused because another Freefall started the brain gets the
/// plain words; any other error stays as it is.
fn another_freefall(error: String) -> String {
    if error.contains(OWNER_ONLY_REASON) {
        ANOTHER_FREEFALL.into()
    } else {
        error
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;
/// What the user adds to the task while it runs: the next message, oldest
/// first, or None.
pub type Added = Box<dyn FnMut() -> Option<String>>;

/// How often the session looks for the answer to an open question.
const ANSWER_POLL: Duration = Duration::from_millis(50);
/// The longest a question stays open, whatever the brain asks for.
const MAX_QUESTION: Duration = Duration::from_secs(60 * 60);
/// After an answer the user's hand still moves away from the button: pointer
/// moves (only those) are no takeover for this long.
const ANSWER_GRACE: Duration = Duration::from_secs(1);
/// The screen goes on showing a window that was just closed or moved until the
/// desktop's compositor draws again (up to 20 ms under xfwm4).
const REDRAWN: Duration = Duration::from_millis(50);
/// How often the session looks for the elements of a frame, while they are read.
const TABLE_POLL: Duration = Duration::from_millis(5);
/// While the screen goes on changing (a spinner, a video), its elements are
/// read at the first change after an action, then this long after it, when the
/// brain takes a picture as it is (CHANGING_S in capture/ring.py), and then
/// this often: not for every picture.
const TABLE_EVERY: Duration = Duration::from_millis(100);
/// A picture taken before that is read only if no later one comes within this
/// long: the brain takes the later one, which would wait behind it.
const TABLE_LAST: Duration = Duration::from_millis(60);
/// The label that says the brain waits for `confirm.reply`.
const WAITING_LABEL: &str = "Waiting for you";

/// The question on the user's screen.
struct Asking {
    confirm_id: String,
    until: Instant,
}

/// A reply's later lines still name the frame it was planned on, and every
/// action in between sends about 10 frames. 160 s of them one after the other.
const KEEP_FRAMES: usize = 4096;
const KEEP_TABLES: usize = 256;

/// From an action to the first picture of what it did: most apps have drawn.
const FIRST: Duration = Duration::from_millis(30);

const POINTER_REFUSAL_HINT: &str =
    "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
const KEYBOARD_REFUSAL_HINT: &str = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";

struct InputRefusal {
    cmd_id: String,
    hint: &'static str,
}

/// Only attribute refusals when the plan identifies exactly one input family.
fn refusal_hint(events: &[plan::PlannedEvent]) -> Option<&'static str> {
    let (mut pointer, mut keys) = (false, false);
    for e in events {
        match e {
            plan::PlannedEvent::MouseMove { .. }
            | plan::PlannedEvent::MouseDown { .. }
            | plan::PlannedEvent::MouseUp { .. }
            | plan::PlannedEvent::Scroll { .. } => pointer = true,
            plan::PlannedEvent::KeyDown { .. }
            | plan::PlannedEvent::KeyUp { .. }
            | plan::PlannedEvent::Unicode { .. } => keys = true,
            plan::PlannedEvent::Sleep { .. } => {}
        }
    }
    match (pointer, keys) {
        (true, false) => Some(POINTER_REFUSAL_HINT),
        (false, true) => Some(KEYBOARD_REFUSAL_HINT),
        _ => None,
    }
}

/// A frame whose elements are to be read.
#[derive(Clone, Copy)]
struct Shot {
    seq: u32,
    region: [f64; 4],
    size: [u32; 2],
    taken: Instant,
    /// A quick picture of a screen that changed: it may well change again.
    moving: bool,
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    /// The brain and the backend can do frames as pixels, and the last one sent.
    pixels: bool,
    sent: Option<(u32, Pixels)>,
    /// The brain may not have that one: the next is sent whole.
    whole: bool,
    /// The last JPEG sent, and whether the last picture differed from the one before.
    jpeg: Vec<u8>,
    changed: bool,
    /// See `take_acted`.
    acted: Option<(Duration, usize)>,
    /// The frame that the reply of the last action was planned on.
    acted_on: Option<u32>,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    /// The last one was read, not empty because the app did not answer.
    table_read: bool,
    /// The last picture showed something else, and its elements were not read.
    table_unread: bool,
    /// Password manager windows as last seen.
    vaults: Vec<[f64; 4]>,
    /// The frame whose elements are being read, and the newest one after it.
    reading: Option<Shot>,
    read_next: Option<Shot>,
    /// When the last frame whose elements were read was taken.
    read_taken: Option<Instant>,
    /// When the first picture that changed after the last action was taken.
    moving_since: Option<Instant>,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Asks the user (`set_confirmer`). None: every answer is no.
    confirmer: Option<Box<dyn Confirmer>>,
    asking: Option<Asking>,
    /// The newest frame when the last question opened. The lines after the
    /// question were planned on it or an older one, so none is dropped until
    /// a line comes that was planned on a newer one.
    asked_on: Option<u32>,
    answered: Option<Instant>,
    /// A request went out and its task has not ended.
    task_active: bool,
    /// A line runs right now; not yet while the picture before it is taken.
    running: bool,
    /// When text was typed last, and `processor_waits` then.
    typed: Option<(Instant, Duration)>,
    /// `busy` of the last picture.
    busy: bool,
    taken_over: bool,
    /// They did it with Esc, which may have been the first of two.
    by_escape: bool,
    added: Option<Added>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    /// How the user's task ended, in the model's words.
    pub result: Option<String>,
    /// The brain's last error, in its words.
    pub error: Option<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
    /// What [`Client::keep_alive`] read and did not act on, oldest first;
    /// `pump` hands it over before reading the socket again.
    unread: VecDeque<Result<Incoming, String>>,
}

/// Messages `keep_alive` holds at most; past that it stops reading (TCP holds
/// the brain back) until `pump` catches up.
const KEEP_UNREAD: usize = 256;

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            pixels: false,
            sent: None,
            whole: false,
            jpeg: Vec::new(),
            changed: false,
            acted: None,
            acted_on: None,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            table_read: false,
            unread: VecDeque::new(),
            table_unread: false,
            vaults: Vec::new(),
            reading: None,
            read_next: None,
            read_taken: None,
            moving_since: None,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            monitor: None,
            confirmer: None,
            asking: None,
            asked_on: None,
            answered: None,
            task_active: false,
            running: false,
            typed: None,
            busy: false,
            taken_over: false,
            by_escape: false,
            added: None,
            log: Vec::new(),
            said: Vec::new(),
            result: None,
            error: None,
            labels: Vec::new(),
            results: Vec::new(),
            refusals: Vec::new(),
        }
    }

    /// Read the brain socket for up to `timeout` without acting on anything:
    /// reading is what answers the brain's keepalive pings (the WebSocket
    /// library sends the pong on its next read). What arrives is held for
    /// `pump`, so a wait outside the session loop (the consent question) keeps
    /// the session open and acts on nothing before the user said yes. Stops
    /// reading once the brain closed or the socket failed.
    pub fn keep_alive(&mut self, timeout: Duration) {
        if self.unread.len() >= KEEP_UNREAD || matches!(self.unread.back(), Some(Ok(Incoming::Closed)) | Some(Err(_))) {
            return;
        }
        match self.t.recv(timeout) {
            Ok(None) => {}
            Ok(Some(m)) => self.unread.push_back(Ok(m)),
            Err(e) => self.unread.push_back(Err(e)),
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Whether a question waits for the user's answer.
    pub fn asking(&self) -> bool {
        self.asking.is_some()
    }

    /// Whether the user took over with the mouse or keyboard, which ends the
    /// task.
    pub fn taken_over(&self) -> bool {
        self.taken_over
    }

    /// Whether it was with Esc: the first press ends a task, so the second one
    /// of "Esc twice" often comes after the end.
    pub fn taken_over_by_escape(&self) -> bool {
        self.taken_over && self.by_escape
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        // Element tables need a bound target; the rest is for every session.
        let mut capabilities: Vec<String> = CAPABILITIES.iter().map(|c| c.to_string()).collect();
        if target_app.is_none() {
            capabilities.retain(|c| c != "ax.elements");
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if matches!(self.cfg.platform.as_deref(), Some("windows" | "linux"))
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let mut create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            platform: self.cfg.platform.clone(),
            owner_nonce: None,
            owner_proof: None,
        };
        let mut expected = None;
        if let Some(token) = &self.cfg.owner_token {
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(token, owner::Role::App, &nonce));
            expected = Some(owner::proof(token, owner::Role::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        let Some(expected) = expected else {
            while Instant::now() < deadline {
                let event = self.pump(deadline - Instant::now()).map_err(another_freefall)?;
                if let Some(BrainEvent::SessionCreated(c)) = event {
                    return Ok(c);
                }
            }
            return Err("no session.created from the brain".into());
        };
        // Until the brain proves the token, nothing it sends is acted on:
        // only session.created is read and every other event is dropped (no
        // command runs, no element table or confirmation reply goes out), as
        // in the Mac app. A brain started with a token closes a session that
        // does not prove it; one that does not answer is no more ours.
        while Instant::now() < deadline {
            let text = match self.t.recv(deadline - Instant::now()) {
                Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                Ok(Some(Incoming::Text(t))) => t,
                Ok(Some(Incoming::Closed)) => {
                    let why = closed(self.t.close_reason());
                    return Err(another_freefall(format!("{NOT_OURS} ({why})")));
                }
                Err(e) => return Err(format!("{NOT_OURS} ({e})")),
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if !c.owner_proof.as_deref().is_some_and(|p| owner::matches(p, &expected)) {
                return Err(NOT_OURS.into());
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            return Ok(c);
        }
        Err(format!("{NOT_OURS} (no session.created from the brain)"))
    }

    /// A line that can change the screen, or a `wait`, ran since the last
    /// call: how long until the first picture of what came of it, and how many
    /// characters were typed.
    pub fn take_acted(&mut self) -> Option<(Duration, usize)> {
        self.acted.take()
    }

    pub fn sent_a_picture(&self) -> bool {
        self.seq > 0
    }

    /// Whether the last picture sent differed from the one before it.
    pub fn picture_changed(&self) -> bool {
        self.changed
    }

    /// Whether the last picture is of an app that may still be drawing what was
    /// typed, because no processor is free.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Only for a picture that changed after typing: the others end the wait.
    fn is_busy(&self) -> bool {
        let Some((at, waits)) = self.typed.filter(|_| self.changed) else {
            return false;
        };
        let since = self.b.capture.processor_waits().map(|now| now.saturating_sub(waits));
        since.is_some_and(|waited| waited > at.elapsed() / 2)
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.task_active = true;
        self.taken_over = false;
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Where what the user adds to the task while it runs comes from.
    pub fn set_added(&mut self, added: Added) {
        self.added = Some(added);
    }

    /// Hand the brain what the user added to the running task. After a stop
    /// or a takeover nothing is taken: that is for [`Client::go_on`].
    pub fn send_added(&mut self) -> Result<(), String> {
        while !self.stopped
            && !self.taken_over
            && let Some(text) = self.take_added()
        {
            self.add(&text)?;
        }
        Ok(())
    }

    fn add(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text, "add": true }))
    }

    pub fn take_added(&mut self) -> Option<String> {
        self.added.as_mut().and_then(|next| next())
    }

    /// Whether the task ended only because the user used the mouse or
    /// keyboard, so that adding to it can go on with it. Not after Esc.
    pub fn can_go_on(&self) -> bool {
        self.cfg.mode == Mode::Drive && self.taken_over && !self.by_escape && !self.stopped && self.added.is_some()
    }

    /// Go on with the task the user took over from, with `text` added to it.
    pub fn go_on(&mut self, text: &str) -> Result<(), String> {
        self.task_active = true;
        self.taken_over = false;
        self.add(text)
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        self.capture(false, true)
    }

    /// The same for the many pictures right after an action: the elements are
    /// read again only when the picture is another one.
    pub fn capture_quick(&mut self) -> Result<bool, String> {
        self.capture(true, true)
    }

    /// Before the first action of a reply, what was drawn since the last
    /// picture (a clock that ticked while the model was thinking) goes out:
    /// the first picture after the action would show it as if the action had.
    fn capture_before(&mut self) -> Result<(), String> {
        if self.b.capture.drawn(Duration::ZERO) == Some(false) {
            return Ok(());
        }
        // Its elements are not read: the list of the next picture would wait
        // behind them.
        if let Err(e) = self.capture(true, false) {
            self.log.push(format!("no frame before an action: {e}"));
        }
        self.still_ours()
    }

    fn capture(&mut self, quick: bool, read: bool) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        // Full screen shows them all: nobody asks for the list.
        let windows = match self.cfg.scope {
            CaptureScope::Private { .. } => self.b.capture.windows(),
            CaptureScope::FullScreen { .. } => Vec::new(),
        };
        let mut plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        if self.cfg.hide_password_managers {
            // Read before the grab; the backend reads again after it (CapturePlan::hidden_after_grab).
            let mut now = self.b.capture.password_manager_windows_for(plan.target_pid);
            let mut waited = 0;
            while now != self.vaults {
                // One was opened, moved or closed: the picture may be older than this list.
                if waited == 10 {
                    self.log.push("no frame: a password manager window keeps moving".into());
                    return Ok(false);
                }
                waited += 1;
                std::thread::sleep(REDRAWN);
                self.vaults = std::mem::replace(&mut now, self.b.capture.password_manager_windows_for(plan.target_pid));
            }
            plan.hide = privacy::hidden_rects(&now, plan.region);
            plan.hide_password_managers = true;
        }
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let (captured, taken) = (self.now(), Instant::now());
        let mut pixels = None;
        if self.pixels {
            pixels = self.b.capture.grab_pixels(display, &plan)?;
            self.pixels = pixels.is_some();
        }
        let (frame, pixels) = match pixels {
            Some((p, owner)) => {
                let (jpeg, width, height) = (Vec::new(), p.width, p.height);
                (
                    Frame {
                        jpeg,
                        width,
                        height,
                        owner,
                    },
                    Some(p),
                )
            }
            None => (self.b.capture.grab(display, &plan)?, None),
        };
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        let ts = self.now();
        self.t.send_binary(match &pixels {
            Some(p) => p.message(ts, seq, self.sent.as_ref().filter(|_| !self.whole)),
            None => media::encode(MediaKind::ScreenFrame, ts, seq, &frame.jpeg),
        })?;
        self.changed = match &pixels {
            Some(p) => self.sent.as_ref().is_none_or(|(_, last)| last != p),
            None => frame.jpeg != self.jpeg,
        };
        self.busy = self.is_busy();
        self.whole = false;
        self.sent = pixels.map(|p| (seq, p));
        self.jpeg = frame.jpeg;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
            busy: self.busy.then_some(true),
        };
        self.send(ev::FRAME_META, &meta)?;
        let region = plan.region;
        let mapping = Mapping { region, frame: size };
        let same = !self.changed && self.frames.back().is_some_and(|(_, last)| *last == mapping);
        self.frames.push_back((seq, mapping));
        while self.frames.len() > KEEP_FRAMES && self.asked_on.is_none() {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            let moving = quick && !same;
            if moving && read {
                self.moving_since.get_or_insert(taken);
            }
            let shot = Shot {
                seq,
                region,
                size,
                taken,
                moving,
            };
            if !read {
                self.table_unread |= !same;
            } else if quick && same {
                self.keep_table(target, shot)?;
            } else {
                self.read_table(target, shot)?;
            }
        }
        Ok(true)
    }

    /// Read the elements of a frame and send them: at once where the backend
    /// has to be waited for, else from `poll_table`. The first request goes
    /// out right after the first frame and needs its elements, so those are
    /// always waited for.
    fn read_table(&mut self, target: TargetBinding, shot: Shot) -> Result<(), String> {
        self.table_unread = false;
        if self.reading.is_some() || self.table_due(&shot) > Duration::ZERO {
            self.read_next = Some(shot);
            return Ok(());
        }
        self.read_next = None;
        self.read_taken = Some(shot.taken);
        if shot.seq > 1 && self.b.ax.start(target, shot.region, shot.size) {
            self.reading = Some(shot);
            return Ok(());
        }
        let tree = self.b.ax.tree(target, shot.region, shot.size);
        self.send_table(target, shot, tree)
    }

    /// How long the elements of `shot` are not to be read yet.
    fn table_due(&self, shot: &Shot) -> Duration {
        let (Some(read), Some(since), true) = (self.read_taken, self.moving_since, shot.moving) else {
            return Duration::ZERO;
        };
        if read < since {
            return Duration::ZERO; // the first change
        }
        let last = if read < since + TABLE_EVERY { since } else { read };
        let due = last + TABLE_EVERY;
        if shot.taken >= due {
            return Duration::ZERO;
        }
        (due + TABLE_LAST).saturating_duration_since(Instant::now())
    }

    /// The frame shows what the one before it did, so the elements that were
    /// read for that one, or are being read, are its own too.
    fn keep_table(&mut self, target: TargetBinding, shot: Shot) -> Result<(), String> {
        if self.read_next.is_some() || self.table_unread {
            return self.read_table(target, shot); // it stands still now: no more waiting
        }
        if let Some(read) = self.reading.as_mut() {
            read.seq = shot.seq;
            return Ok(());
        }
        match self.tables.back() {
            Some((table, _)) if self.table_read => {
                let table = table.clone();
                self.send_unchanged(table, shot)
            }
            _ => self.read_table(target, shot),
        }
    }

    /// Send the elements that were read meanwhile, with the frame they were
    /// read for.
    fn poll_table(&mut self) -> Result<(), String> {
        let Some(target) = self.binding() else {
            return Ok(());
        };
        let over = self.stopped || self.guard.tripped().is_some();
        if let Some(shot) = self.reading {
            let Some(tree) = self.b.ax.finished() else {
                return Ok(());
            };
            self.reading = None;
            if !over {
                self.send_table(target, shot, tree)?;
            }
        }
        match self.read_next.take() {
            Some(shot) if !over => self.read_table(target, shot),
            _ => Ok(()),
        }
    }

    fn send_table(
        &mut self,
        target: TargetBinding,
        shot: Shot,
        tree: Result<Vec<privacy::AxNode>, String>,
    ) -> Result<(), String> {
        let Shot { seq, size, .. } = shot;
        self.table_read = tree.is_ok();
        // A busy app: an empty list for this frame, and the run goes on. With
        // none at all the brain would show the last list next to the new picture.
        let tree = tree.unwrap_or_else(|why| {
            self.log.push(format!("no elements for a frame: {why}"));
            Vec::new()
        });
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send_unchanged(table, shot);
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES && self.asked_on.is_none() {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// The last table is this frame's too.
    fn send_unchanged(&mut self, table: String, shot: Shot) -> Result<(), String> {
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: shot.seq,
                frame: shot.size,
                elements: None,
                truncated: None,
                unchanged: Some(true),
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        self.poll_answer()?;
        self.poll_table()?;
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let mut timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        if self.asking.is_some() {
            timeout = timeout.min(ANSWER_POLL);
        }
        if self.reading.is_some() {
            timeout = timeout.min(TABLE_POLL);
        } else if let Some(shot) = &self.read_next {
            timeout = timeout.min(self.table_due(shot));
        }
        let incoming = match self.unread.pop_front() {
            Some(unread) => Some(unread?),
            None => self.t.recv(timeout)?,
        };
        let text = match incoming {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(_)) => return Ok(None), // agent voice: not in this skeleton
            Some(Incoming::Closed) => return Err(closed(self.t.close_reason())),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => {
                self.session = Some(c.session.clone());
                self.pixels = c.pixels == Some(true);
                self.whole = true; // a new session has no picture to lay changes over
            }
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.task_active = false;
                    self.asked_on = None;
                    self.release_input();
                }
                if l.label != WAITING_LABEL {
                    if self.asking.is_some() {
                        self.log
                            .push("the question closed without an answer, which means no".into());
                    }
                    // The brain no longer waits (its own time ran out, or the
                    // task was stopped): a yes now would answer nothing.
                    self.close_question();
                }
                self.labels.push(l.label.clone());
            }
            BrainEvent::Say(s) => self.said.push(s.text.clone()),
            BrainEvent::Error(e) => {
                if e.code == "bad_event" {
                    self.whole = true; // it may be a frame the brain did not take
                }
                self.log
                    .push(without_typed_text(&format!("brain error {}: {}", e.code, e.message)));
                self.error = Some(without_typed_text(&e.message));
            }
            BrainEvent::Commands(c) => {
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => self.confirm(r)?,
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame).unwrap_or_else(|why| {
                            self.log.push(format!("no elements for a question: {why}"));
                            Vec::new()
                        });
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            // The label of a new session says that no task runs, and often
            // comes after the request went out.
            BrainEvent::TaskUpdated(t) if t.state == "active" && !self.taken_over => self.task_active = true,
            BrainEvent::TaskUpdated(t) if t.state == "done" && t.origin != "model" => {
                self.result = t.notes.last().cloned();
            }
            BrainEvent::TaskUpdated(_) | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Put the model's question (`confirm.request`) to the user. Not being
    /// able to ask is a no.
    fn confirm(&mut self, r: &ConfirmRequest) -> Result<(), String> {
        // One question at a time: a new one replaces nothing the user reads.
        let asked = match self.confirmer.as_mut() {
            Some(c) if !self.stopped && self.asking.is_none() => c.ask(r),
            _ => return self.reply(&r.confirm_id, None, &r.summary),
        };
        if let Err(e) = asked {
            self.log.push(format!("could not ask, so the answer is no: {e}"));
            return self.reply(&r.confirm_id, None, &r.summary);
        }
        // A countdown that is negative, NaN or huge must not panic or stay.
        let wait = Duration::try_from_secs_f64(r.countdown_s).unwrap_or(MAX_QUESTION);
        self.asking = Some(Asking {
            confirm_id: r.confirm_id.clone(),
            until: Instant::now() + wait.min(MAX_QUESTION),
        });
        self.asked_on = Some(self.seq);
        self.acted_on = None; // the question comes and goes on the screen
        self.log
            .push(without_typed_text(&format!("asked the user: {}", r.summary)));
        Ok(())
    }

    /// `answer`: None when nobody could be asked, which is a no as well.
    fn reply(&mut self, confirm_id: &str, answer: Option<bool>, summary: &str) -> Result<(), String> {
        let approved = answer == Some(true);
        self.log
            .push(without_typed_text(&format!("confirm {approved:?}: {summary}")));
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: confirm_id.to_string(),
                approved,
                answered: answer.is_none().then_some(false),
            },
        )
    }

    /// Send the user's answer to the open question, or no at its deadline.
    fn poll_answer(&mut self) -> Result<(), String> {
        let (Some(q), Some(c)) = (self.asking.as_ref(), self.confirmer.as_mut()) else {
            return Ok(());
        };
        let late = Instant::now() >= q.until;
        let (answer, why) = match c.answer() {
            // A yes that came with the deadline is late: the brain gave up.
            _ if late => (Some(false), "no answer in time"),
            Ok(None) => return Ok(()),
            Ok(Some(yes)) => (Some(yes), "the user answered"),
            Err(e) => {
                self.log.push(format!("the question failed, so the answer is no: {e}"));
                (None, "the question failed")
            }
        };
        if late {
            c.cancel();
        }
        // The clicks and keys that answered are not a takeover; a stop is.
        self.poll_user()?;
        let Some(q) = self.asking.take() else {
            return Ok(()); // stopped just now: the stop answered
        };
        self.answered = Some(Instant::now());
        self.reply(&q.confirm_id, answer, why)
    }

    fn close_question(&mut self) {
        if self.asking.take().is_some()
            && let Some(c) = self.confirmer.as_mut()
        {
            c.cancel();
        }
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
                self.acted = Some((Duration::ZERO, 0)); // the model gave the screen its time
                self.moving_since = None;
            }
            // Taken off first: a stop seen while it is checked reports the
            // rest of the queue, and this one reports itself.
            self.queue.pop_front();
            let result = self.execute(&c);
            if !result.ok {
                // The user may have broken it off: the brain hears of a stop
                // or a takeover before the line that failed because of it.
                self.poll_user()?;
            }
            self.running = false;
            self.finished.push(result);
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        // The brain sent this before it heard that the user took over.
        if self.taken_over && !matches!(line, Line::Release { .. }) {
            return Err(INTERRUPTED.into());
        }
        let typed = match &line {
            Line::Type { text } | Line::TypeElement { text, .. } => text.chars().count(),
            _ => 0,
        };
        if !self.cfg.mode.posts_nothing() {
            // As long as the brain counts a line and the text before it as one.
            self.typed = self.typed.filter(|(at, _)| at.elapsed() < Duration::from_secs(1));
            self.acted = Some((FIRST, typed + self.acted.map_or(0, |a| a.1)));
            self.moving_since = None;
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        // Letting go is always allowed; nothing else happens while the user
        // reads a question.
        if self.asking.is_some() && !matches!(line, Line::Release { .. }) {
            return Err("bad_command: waiting for the user's answer".into());
        }
        if self
            .asked_on
            .is_some_and(|asked| c.frame_seq.or(c.seq).is_some_and(|s| s > asked))
        {
            self.asked_on = None;
        }
        let planned_on = c.frame_seq.or(c.seq);
        if !self.cfg.mode.posts_nothing()
            && !matches!(line, Line::Release { .. })
            && (self.acted_on.is_none() || self.acted_on != planned_on)
        {
            self.acted_on = planned_on;
            self.capture_before()?;
        }
        self.running = true;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        // Keys, text and waits use nothing of the frame: they run also when it is gone.
        let events = if plan::needs_mapping(&line) {
            let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
            let mapping = self
                .frames
                .iter()
                .find(|(s, _)| *s == seq)
                .map(|(_, m)| *m)
                .ok_or("no_frame_mapping")?;
            plan::plan(&line, &mapping)?
        } else {
            plan::plan_unmapped(&line)?
        };
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        let via = self.post(&c.cmd_id, &events, target)?;
        if typed > 0 {
            self.typed = self.b.capture.processor_waits().map(|waits| (Instant::now(), waits));
        }
        Ok(json!({ "via": via }))
    }

    /// Between a slow check and the input it was for: a stop or a takeover
    /// meanwhile ends the line before anything of it goes out.
    fn still_ours(&mut self) -> Result<(), String> {
        self.poll_user()?;
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        if self.taken_over {
            return Err(INTERRUPTED.into());
        }
        Ok(())
    }

    fn post(
        &mut self,
        cmd_id: &str,
        events: &[plan::PlannedEvent],
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        self.b.input.post(events, self.cfg.mode, target).inspect_err(|e| {
            // Part of the events may have gone out: let go of anything
            // the agent still holds before reporting the failure.
            let released = self.release_input();
            if !released.is_empty() {
                self.log.push(format!("released after a failed post: {released:?}"));
            }
            if self.cfg.platform.as_deref() == Some("windows")
                && self.cfg.mode == Mode::Background
                && e == "off_target_window"
                && let Some(hint) = refusal_hint(events)
            {
                self.refusals.push(InputRefusal {
                    cmd_id: cmd_id.to_string(),
                    hint,
                });
            }
        })
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Who asks the user the model's questions.
    pub fn set_confirmer(&mut self, confirmer: Box<dyn Confirmer>) {
        self.confirmer = Some(confirmer);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; only drive
    /// opens it, through an input backend that can.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        if self.cfg.mode != Mode::Drive {
            return Err("bad_command: this client cannot open apps or folders yet".into());
        }
        let opened = self.b.input.open(name)?;
        Ok(json!({ "via": "launcher", "open": opened.kind, "opened_app": opened.name }))
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(
                        current.role.as_str(),
                        "field" | "combobox" | "document" | privacy::SECURE_ROLE
                    )))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        // Reading the app's elements again can take seconds.
        self.still_ours()?;
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). In drive a key, a
    /// click or a scroll takes over for as long as the task runs: between two
    /// commands the agent decides on a screen the user is changing. Shift, Ctrl,
    /// Alt or Super alone changes nothing there: if it is still down at the next
    /// line, the input backend refuses that one and the model hears why. Answering
    /// a question is no takeover. Esc twice applies in every mode. Both let go
    /// of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide) && self.asking.is_none();
        let moved = e.kind == UserEventKind::MouseMove;
        let answered = moved && self.answered.is_some_and(|t| t.elapsed() < ANSWER_GRACE);
        let alone = e.kind == UserEventKind::ModifierDown && !self.running;
        let busy = interrupts
            && !answered
            && ((!self.queue.is_empty() && !alone)
                || !self.b.input.held().is_empty()
                || (self.cfg.mode == Mode::Drive && self.task_active && !moved && !alone));
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => {
                self.taken_over = true;
                self.by_escape = e.kind == UserEventKind::KeyDown { escape: true };
                NackScope::UserInput
            }
            Decision::KillAll => {
                self.stopped = true;
                self.close_question();
                NackScope::Escape
            }
        };
        // The brain stops the task on either; what follows is not a takeover.
        self.task_active = false;
        self.asked_on = None;
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some(INTERRUPTED.into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }

    /// The CLI prints these once at exit, after releasing input.
    pub fn refusal_hints(&self) -> impl Iterator<Item = String> + '_ {
        self.refusals.iter().map(|r| format!("{}: {}", r.cmd_id, r.hint))
    }
}

/// Exit, an error or a panic: never leave a key or button down.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        self.close_question();
        let _ = self.release_input();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_hint_needs_one_unambiguous_input_family() {
        use crate::lines::parse;
        use crate::plan::plan;
        let m = Mapping {
            region: [0.0, 0.0, 10.0, 10.0],
            frame: [10, 10],
        };
        let planned = |l: &str| plan(&parse(l).unwrap(), &m).unwrap();
        assert_eq!(refusal_hint(&planned("click 1 1")), Some(POINTER_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned(r#"type "x""#)), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("press a")), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("wait 10")), None, "sleeps only");
        assert_eq!(refusal_hint(&[]), None, "nothing to post");
        let mixed = [planned("click 1 1"), planned("press a")].concat();
        assert_eq!(refusal_hint(&mixed), None, "both families: no guess");
    }
}
