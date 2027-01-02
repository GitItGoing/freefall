//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows [--fake] [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//!                  [--show-password-managers]
//! ```
//!
//! Password manager windows are blacked out of every frame unless
//! `--show-password-managers` is given.
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A client without a confirmer (`RunHooks::confirmer`) answers every
//! question with no.

use std::time::{Duration, Instant};

use crate::backend::{Backends, Confirmer};
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, WindowInfo, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, DisplayInfo, Mode};
use crate::session::{ANOTHER_FREEFALL, Added, Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Accept the recipients the run names without being asked (real runs
    /// ask in the terminal before the first frame).
    pub yes: bool,
    /// Send password manager windows as they are (`--show-password-managers`);
    /// by default every frame blacks them out.
    pub show_password_managers: bool,
}

impl Args {
    /// Whether this run asks for something; without, it only checks the
    /// connection.
    pub fn has_request(&self) -> bool {
        self.text.is_some()
    }
}

/// `--seconds` when not given. In drive a little longer than the brain's own
/// limit (max_seconds in config.py), which says more when it ends a task.
const SECONDS: u64 = 30;
const DRIVE_SECONDS: u64 = 1860;

/// The arguments of a client without a drive consent step: drive is refused.
pub fn parse_args(args: &[String]) -> Result<Args, String> {
    parse(args, false)
}

/// The arguments of a client that asks for drive consent (`RunHooks::drive`)
/// and whose input backend follows the drive rules.
pub fn parse_args_full(args: &[String]) -> Result<Args, String> {
    parse(args, true)
}

fn parse(args: &[String], full: bool) -> Result<Args, String> {
    let mut seconds = None;
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: SECONDS,
        yes: false,
        show_password_managers: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => seconds = Some(value()?.parse().map_err(|_| "seconds must be a number")?),
            "--fake" => a.fake = true,
            "--yes" => a.yes = true,
            "--show-password-managers" => a.show_password_managers = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    a.seconds = seconds.unwrap_or(if a.mode == Mode::Drive { DRIVE_SECONDS } else { SECONDS });
    // TODO(drive): on Windows drive stays refused until (1) it has the consent
    // step Linux has (`RunHooks::drive`) and (2) the drive fixes from the #55 review have run on a real Windows
    // desktop: held keys left out of the modifier guard and released on Esc
    // twice, takeover, a cut-short SendInput and exit (plan::Held,
    // Input::release_all, Client's Drop); takeover firing while a batch runs
    // (Client::poll_user before every command); drive points and keys
    // refused outside the target in Private mode (keys::require_on_target).
    // All are built and tested with fakes; none has run on Windows yet.
    if a.mode == Mode::Drive && !full {
        return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
    }
    if a.mode == Mode::Drive && a.fake {
        return Err("--fake never touches this computer, so it has no drive mode".into());
    }
    // Background acts only on a bound app, and only --private binds one: a full
    // screen session would answer every acting line with no_target_app (#1155).
    if a.mode == Mode::Background && a.private.is_none() {
        return Err("background mode acts on one app: add --private APP, for example --private notepad".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    Ok(a)
}

/// Platforms whose `--private` session starts on the display showing the
/// bound app (`private_display`) instead of display 1. On Windows and X11
/// the app can sit on any monitor; a Wayland window stream is one display,
/// which this picks too. macOS keeps display 1.
fn picks_private_display(platform: Option<&str>) -> bool {
    matches!(platform, Some("windows" | "linux"))
}

/// The display a `--private` session starts on when there are several: the
/// one showing most of the bound app's top window (`Capture::placed_windows`).
/// On Linux an app with only minimized windows starts where they were, and one
/// with no window yet on display 1.
/// That shows nothing: every frame still takes only windows that are on screen.
/// Windows keeps refusing (None).
fn startup_private_display(
    platform: Option<&str>,
    binding: TargetBinding,
    displays: &[DisplayInfo],
    windows: &[WindowInfo],
) -> Option<u32> {
    private_display(binding, displays, windows).or_else(|| {
        let mut placed = windows.to_vec();
        placed.iter_mut().for_each(|w| w.on_screen = true);
        (platform == Some("linux")).then(|| private_display(binding, displays, &placed).unwrap_or(1))
    })
}

pub const USAGE: &str = "usage: [--fake] [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] [--seconds N] [--yes] [--show-password-managers]
Without --text, check the brain connection and exit. The default mode is dry-run.
--fake uses a simulated desktop. It does not select an offline model.";

/// Print what parsing stopped on, with the usage lines of this OS (`more`),
/// and give the exit code: help is an answer, everything else an error.
pub fn usage_exit(message: &str, more: &[&str]) -> i32 {
    let lines = std::iter::once(message).chain(more.iter().copied().filter(|_| message.ends_with(USAGE)));
    let text = lines.collect::<Vec<_>>().join("\n");
    if message == USAGE {
        println!("{text}");
        0
    } else {
        eprintln!("{text}");
        2
    }
}

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, a
/// scripted demo model was asked to act outside dry-run, or the model spec
/// can never work (a vendor with no model, public #2487).
const REFUSED_REQUEST: [&str; 4] = ["missing_key", "dry_run_only", "bad_config", "no_task"];
/// What a run without `--text` prints: it captured nothing.
pub const NO_SCREEN_SENT: &str = "connected, no screen sent (no --text: connection check only)";
/// Printed for a brain this launch did not start: it holds no token we
/// gave it, so it cannot prove what it is.
pub const NOT_VERIFIED: &str = "brain not verified: this launch did not start the brain";

/// A brain that another program started does not take drive consent from us.
pub const DRIVE_NOT_OURS: &str = "this brain does not allow drive mode, because this launch did not start it. \
     Close it and start both together (on Linux: `freefall --mode drive --text \"...\"`), or set drive_allowed in the \
     brain's own config";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 3 when another Freefall's brain refused
/// the run, 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            if e.starts_with(ANOTHER_FREEFALL) {
                ANOTHER_FREEFALL_EXIT
            } else {
                1
            }
        }
    }
}

/// The exit code when another Freefall's brain refused this run: the Start
/// menu entry tells the user to close that Freefall instead of starting a
/// second brain that cannot get the port.
pub const ANOTHER_FREEFALL_EXIT: i32 = 3;

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => return usage_exit(&e, &[]),
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    let mut hooks = RunHooks::fake();
    if !a.fake {
        hooks.consent = Some(consent::Gate::terminal(a.yes));
    }
    exit_code(run_with_output(client_name, &a, backends, hooks, |line| {
        println!("{line}")
    }))
}

/// Where a run is, for a program that shows it in a window of its own.
#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    /// The brain answered: who gets the screen, and the key its model lacks.
    Connected {
        recipients: Vec<String>,
        missing_key: Option<String>,
    },
    /// The task is with the brain (again, after a pause).
    Working,
    /// The user took over; what they add next goes on with the task.
    Paused,
    /// The task is over: what the model wrote, and whether the user stopped it.
    Ended {
        said: Vec<String>,
        result: Option<String>,
        /// The brain's last error, also one the task got over.
        error: Option<String>,
        stopped: bool,
    },
}

/// Hears every [`Note`] of a run.
pub type Noted = Box<dyn FnMut(&Note)>;

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// The consent step before the first frame. None only for `--fake`
    /// runs, which send the fixture frame, never this computer's screen.
    pub consent: Option<consent::Gate>,
    /// The owner token of the brain this run started itself (Windows starts
    /// the bundled brain). None: the token a launcher put in the environment
    /// for this brain URL, if any (`owner::from_env`).
    pub owner_token: Option<String>,
    /// Asks the user the model's questions. None: every answer is no.
    pub confirmer: Option<Box<dyn Confirmer>>,
    /// The drive consent step, before anything connects. Drive without it is
    /// refused.
    pub drive: Option<consent::DriveGate>,
    /// What the user adds to the task while it runs.
    pub added: Option<Added>,
    /// Told where the run is.
    pub note: Option<Noted>,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target, no user input, no
    /// consent step.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            consent: None,
            owner_token: None,
            confirmer: None,
            drive: None,
            added: None,
            note: None,
        }
    }
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once.
    if a.has_request() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut note = hooks.note.take().unwrap_or_else(|| Box::new(|_| {}));
    let mut cfg = ClientConfig::new(client_name);
    // First of all: the brain hears about drive only after a yes.
    if a.mode == Mode::Drive && a.has_request() {
        hooks
            .drive
            .as_mut()
            .ok_or("drive mode needs a consent step, and this client has none")?
            .check()?;
        cfg.drive_consent = true;
        output("drive consent: accepted for this run only".into());
    }
    // A brain this launch started proves its token before anything is sent
    // (Session::start fails otherwise); any other brain is named unverified.
    cfg.owner_token = hooks.owner_token.clone().or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    // Without a request the run only checks the connection: nobody was asked
    // about drive, and the brain refuses it without that yes.
    let checks_only = a.mode == Mode::Drive && !a.has_request();
    cfg.mode = if checks_only { Mode::DryRun } else { a.mode };
    cfg.hide_password_managers = !a.show_password_managers;
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if picks_private_display(cfg.platform.as_deref()) {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => startup_private_display(
                    cfg.platform.as_deref(),
                    hooks.target,
                    displays,
                    &backends.capture.placed_windows(),
                )
                .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(confirmer) = hooks.confirmer {
        c.set_confirmer(confirmer);
    }
    if let Some(added) = hooks.added {
        c.set_added(added);
    }
    let created = c.start(Duration::from_secs(5)).map_err(|e| {
        // The brain refuses drive to a program that did not start it, and
        // says only this. The yes was sent, so it is not the consent.
        if a.mode == Mode::Drive && !verified && e.contains("missing consent") {
            DRIVE_NOT_OURS.to_string()
        } else {
            e
        }
    })?;
    output(format!("session {} with {}", created.session, created.brain));
    if verified {
        output("brain verified: it is the brain this launch started".into());
    } else {
        output(format!("{NOT_VERIFIED} at {}", a.brain));
    }
    output(disclosure::line(&created, &disclosure::env_base_url));
    // A brain on another machine receives the screen itself.
    let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
    recipients.extend(disclosure::brain_recipient(&a.brain));
    note(&Note::Connected {
        recipients: recipients.clone(),
        missing_key: created.missing_key_env.clone(),
    });
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened.
    if !a.has_request() {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    }
    // The brain has no key for its model: say how to fix it before the consent
    // question and the first frame (public #2555). The run goes on: instant
    // commands ("scroll down") need no model, and any other request ends with
    // the brain's missing_key error.
    if let Some(env) = created.missing_key_env.as_deref() {
        output(missing_key_fix(env, c.cfg.platform.as_deref()));
    }
    // Real runs: the user accepts the recipients before the first frame.
    if let Some(gate) = &mut hooks.consent {
        // Keep reading the socket while the user reads the question: the
        // brain's keepalive closed a session left unread for about 40 s
        // (public #2555). Nothing read here is acted on before the yes.
        gate.check(&recipients, &mut output, &mut || c.keep_alive(KEEP_ALIVE_READ))?;
    }
    let sent = c.capture_once()?;
    for line in log_lines("capture", c.log.drain(..)) {
        output(line);
    }
    if !sent {
        // A refused first capture (Private-mode plan or guard) used to leave
        // no trace: the run exited 0 with nothing on screen (#793).
        output("first capture sent no frame".into());
    }
    if let Some(text) = &a.text {
        c.send_text(text)?;
    }
    note(&Note::Working);
    let outcome = loop {
        let start = Instant::now();
        let outcome = wait_for_task(&mut c, Duration::from_secs(a.seconds), || start.elapsed());
        if outcome.is_ok() || !c.can_go_on() {
            break outcome;
        }
        output(LET_GO.into());
        note(&Note::Paused);
        match wait_to_go_on(&mut c, GO_ON_WITHIN, HANDS_OFF) {
            Ok(true) => {
                output("going on with the task".into());
                note(&Note::Working);
            }
            Ok(false) => break outcome,
            Err(e) => break Err(e),
        }
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for line in last_words(&c) {
        output(line);
    }
    note(&Note::Ended {
        said: c.said.clone(),
        result: c.result.clone(),
        error: c.error.clone(),
        stopped: c.stopped() || c.taken_over(),
    });
    if c.stopped() {
        output("stopped: you stopped it (Esc twice, or the stop command)".into());
    } else if c.taken_over_by_escape() {
        output("stopped: you pressed Esc, so Freefall let go".into());
    } else if c.taken_over() {
        output("stopped: you used the mouse or keyboard, so Freefall let go".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    // Windows Background input refusals, one hint per command (public #900).
    for hint in c.refusal_hints() {
        output(hint);
    }
    // The rest of the session log: capture refusals, brain errors,
    // questions and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    outcome
}

/// What the model wrote to the user: its question, or how the task ended.
fn last_words<T: Transport>(c: &Client<T>) -> Vec<String> {
    let mut lines: Vec<String> = c.said.iter().map(|s| format!("say: {s}")).collect();
    if let Some(r) = c.result.as_ref().filter(|r| !c.said.contains(r)) {
        lines.push(format!("result: {r}"));
    }
    lines
}

/// How long one keepalive read waits while the consent question is open: it
/// only takes what is there, so the answer is not held up.
const KEEP_ALIVE_READ: Duration = Duration::from_millis(1);

/// How to set the model key the brain is missing. Only a plain variable name
/// is printed; anything else the brain reports becomes a generic name.
fn missing_key_fix(env: &str, platform: Option<&str>) -> String {
    let plain = !env.is_empty() && env.len() <= 128 && env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let name = if plain { env } else { "the model API key" };
    if platform == Some("windows") || !plain {
        format!(
            "Missing model key. Set {name} in your user environment variables, then restart the brain and Freefall."
        )
    } else {
        format!(
            "Missing model key. Run export {name}=<your key>, then restart the brain and Freefall from that terminal."
        )
    }
}

/// Session log lines for the terminal, each with `prefix`. A run whose
/// target stays hidden logs the same refusal on every capture, so repeats
/// in a row print once with a count.
pub fn log_lines(prefix: &str, log: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut runs: Vec<(String, usize)> = Vec::new();
    for line in log {
        match runs.last_mut() {
            Some((last, n)) if *last == line => *n += 1,
            _ => runs.push((line, 1)),
        }
    }
    runs.into_iter()
        .map(|(line, n)| match n {
            1 => format!("{prefix}: {line}"),
            n => format!("{prefix}: {line} (x{n})"),
        })
        .collect()
}

/// How often the screen is sent when nothing happens.
const SLOW: Duration = Duration::from_secs(1);
/// From the start of one picture to the next while the brain waits for them. A
/// capture that takes longer still leaves a `PAUSE` for commands.
const QUICK: Duration = Duration::from_millis(40);
const PAUSE: Duration = Duration::from_millis(10);
/// How long the pictures come quickly after an action that changes nothing, and
/// after the first change: a little longer than the brain waits (answer_limit in
/// brain/loop.py, CHANGING_S and TYPED_S in capture/ring.py).
const ANSWER: Duration = Duration::from_millis(400);
const CHANGING: Duration = Duration::from_millis(150);
const TYPED: Duration = Duration::from_millis(5);
/// The same while no picture can be taken: the brain gives up after as long
/// (app_response_timeout_s).
const NO_PICTURE: Duration = Duration::from_millis(1500);
/// While no processor is free after typing (`Client::busy`), the pictures go on
/// until the screen stood still for as long as the brain asks (STILL_S), at
/// most this many times NO_PICTURE (BUSY).
const STILL: Duration = Duration::from_micros(500);
const BUSY: u32 = 3;

/// When the next picture is due: soon after an action and then often, for as
/// long as the brain may wait for one.
#[derive(Default)]
struct Pace {
    /// When the last picture was begun and done.
    began: Duration,
    taken: Duration,
    acted: Duration,
    /// The first one after an action is due then.
    first: Duration,
    /// Characters typed, by lines less than a second apart (as the brain counts).
    typed: usize,
    /// Quick pictures until one was started after that.
    until: Option<Duration>,
    changed: bool,
}

impl Pace {
    fn acted(&mut self, now: Duration, first: Duration, typed: usize) {
        let on = now < self.acted + SLOW;
        self.typed = typed + if on { self.typed } else { 0 };
        (self.acted, self.first) = (now, now + first);
        self.until = Some(now + ANSWER);
        self.changed = false;
    }

    fn quick(&self) -> bool {
        self.until.is_some()
    }

    fn due(&self) -> Duration {
        if self.quick() {
            // One from before the action does not put it off.
            if self.began < self.acted {
                return self.first;
            }
            (self.began + QUICK).max(self.taken + PAUSE)
        } else {
            self.taken + SLOW
        }
    }

    /// A picture was sent, and whether it differs from the one before it;
    /// `None`: it could not be taken. `busy`: see `Client::busy`.
    fn took(&mut self, began: Duration, now: Duration, sent: Option<bool>, busy: bool) {
        (self.began, self.taken) = (began, now);
        if sent == Some(true) && self.quick() && !self.changed {
            self.changed = true;
            self.until = Some(now + (CHANGING + TYPED * self.typed as u32).min(NO_PICTURE));
        }
        if busy && let Some(until) = self.until {
            let still = now + CHANGING + STILL * self.typed as u32;
            self.until = Some(until.max(still.min(self.acted + BUSY * NO_PICTURE)));
        }
        let over = match sent {
            Some(_) => self.until.is_some_and(|t| began >= t),
            None => began >= self.acted + NO_PICTURE,
        };
        if over {
            self.until = None;
        }
    }
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
) -> Result<(), String> {
    let mut pace = Pace::default();
    if !c.sent_a_picture() {
        // An app just bound for Private mode may first have to draw itself anew.
        pace.acted(Duration::ZERO, QUICK, 0);
    }
    // Time a question was open is the user's, not the task's.
    let mut asked = Duration::ZERO;
    let mut before = Duration::ZERO;
    loop {
        let now = elapsed();
        if c.asking() {
            asked += now.saturating_sub(before);
        }
        before = now;
        let remaining = budget.saturating_add(asked).saturating_sub(now);
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        c.send_added()?;
        let wait = pace.due().saturating_sub(now).min(Duration::from_millis(100));
        let event = c.pump(remaining.min(wait))?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        match event {
            // A part the model ticked off its own list ends nothing.
            Some(BrainEvent::TaskUpdated(t)) if t.origin != "model" => match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            },
            // The brain refused the request before any task existed: no task
            // will ever end, so stop now with its words instead of waiting
            // out --seconds and saying "timed out".
            Some(BrainEvent::Error(e)) if REFUSED_REQUEST.contains(&e.code.as_str()) => return Err(e.message),
            _ => {}
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if !c.asking() && now >= budget.saturating_add(asked) {
            break;
        }
        if let Some((first, typed)) = c.take_acted() {
            pace.acted(now, first, typed);
        }
        if now >= pace.due() {
            let taken = if pace.quick() {
                c.capture_quick()
            } else {
                c.capture_once()
            };
            let sent = match taken {
                Ok(sent) => sent.then(|| c.picture_changed()),
                // A window that opens or closes just now can fail a picture.
                // Only one at the slow rate ends the run.
                Err(e) if pace.quick() => {
                    c.log.push(format!("no frame right after an action: {e}"));
                    None
                }
                Err(e) => return Err(e),
            };
            pace.took(now, elapsed(), sent, sent.is_some() && c.busy());
        }
    }
    Err(TASK_TIMEOUT.into())
}

/// How long a task the user took over from waits for them to add to it.
const GO_ON_WITHIN: Duration = Duration::from_secs(10 * 60);
/// The key that sent the message and the hand on the mouse are not the next
/// takeover.
const HANDS_OFF: Duration = Duration::from_millis(500);
const LET_GO: &str = "paused: you used the mouse or keyboard, so Freefall let go. To go on with the same task within \
     10 minutes: freefall add \"what to change, or just go on\". To end it: Ctrl+C, Esc twice or the stop command.";

/// Wait until the user adds to the task they took over from, then go on with
/// it. Nothing is captured meanwhile. False: they stopped it, or the time is up.
fn wait_to_go_on<T: Transport>(c: &mut Client<T>, within: Duration, hands_off: Duration) -> Result<bool, String> {
    let mut until = Instant::now() + within;
    let mut text = None;
    while Instant::now() < until {
        c.poll_user()?;
        c.pump(Duration::from_millis(50).min(hands_off))?;
        if c.stopped() {
            return Ok(false);
        }
        if text.is_none() {
            text = c.take_added();
            if text.is_some() {
                until = Instant::now() + hands_off;
            }
        }
    }
    if let Some(text) = &text {
        c.go_on(text)?;
    }
    Ok(text.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safety::{Decision, UserEvent, UserEventKind};

    /// A drive session whose user adds `messages` and gives the OS `input`,
    /// one batch per poll. Returns the client and the brain's end.
    fn adding(
        messages: &[&str],
        input: Vec<Vec<UserEvent>>,
    ) -> (Client<crate::transport::MemTransport>, crate::transport::MemTransport) {
        use crate::protocol::{encode, ev};
        let (transport, mut brain) = crate::transport::mem_pair();
        let mut cfg = ClientConfig::new("test");
        (cfg.mode, cfg.drive_consent) = (Mode::Drive, true);
        let mut c = Client::new(cfg, transport, fakes::backends(None).0);
        let created = serde_json::json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        c.capture_once().unwrap();
        let mut messages = messages.iter().map(|m| m.to_string()).collect::<Vec<_>>().into_iter();
        c.set_added(Box::new(move || messages.next()));
        let mut input = input.into_iter();
        c.set_user_monitor(Box::new(move || input.next().unwrap_or_default()));
        (c, brain)
    }

    /// The requests the brain got so far, and how many pictures.
    fn requests(brain: &mut crate::transport::MemTransport) -> (Vec<serde_json::Value>, usize) {
        use crate::transport::Incoming;
        let (mut texts, mut pictures) = (Vec::new(), 0);
        while let Ok(Some(m)) = brain.recv(Duration::from_millis(1)) {
            match m {
                Incoming::Text(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                    if v["type"] == crate::protocol::ev::INPUT_TEXT_APPEND {
                        texts.push(v["data"].clone());
                    }
                }
                Incoming::Binary(_) => pictures += 1,
                Incoming::Closed => break,
            }
        }
        (texts, pictures)
    }

    fn update(brain: &mut crate::transport::MemTransport, kind: &str, data: serde_json::Value) {
        brain
            .send_text(crate::protocol::encode(kind, Some("s_1"), 1.0, 2, &data))
            .unwrap();
    }

    const PRESS: UserEvent = UserEvent {
        kind: UserEventKind::KeyDown { escape: false },
        tag: 0,
        t: 1.0,
    };

    fn esc(t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        }
    }

    #[test]
    fn what_the_user_adds_goes_to_the_running_task_in_order() {
        let (mut c, mut brain) = adding(&["with a washer", "not on the ground floor"], vec![]);
        c.send_text("find flats").unwrap();
        // A refused message ends nothing.
        let refused = serde_json::json!({"code": "add_refused", "message": "Not added: too long."});
        update(&mut brain, crate::protocol::ev::ERROR, refused);
        let start = Instant::now();
        let outcome = wait_for_task(&mut c, Duration::from_millis(300), || start.elapsed());
        assert_eq!(outcome, Err(TASK_TIMEOUT.into()));
        assert_eq!(
            requests(&mut brain).0,
            [
                serde_json::json!({"text": "find flats"}),
                serde_json::json!({"text": "with a washer", "add": true}),
                serde_json::json!({"text": "not on the ground floor", "add": true}),
            ]
        );
    }

    #[test]
    fn a_takeover_is_never_undone_by_a_message_that_comes_with_it() {
        let (mut c, mut brain) = adding(&["with a washer"], vec![vec![PRESS]]);
        c.send_text("find flats").unwrap();
        let start = Instant::now();
        let _ = wait_for_task(&mut c, Duration::from_millis(200), || start.elapsed());
        assert!(c.taken_over() && c.can_go_on());
        assert_eq!(requests(&mut brain).0.len(), 1, "the message still waits");
        assert!(c.take_added().is_some());
    }

    #[test]
    fn after_a_takeover_the_next_message_goes_on_and_the_enter_before_it_does_not_end_it() {
        let batches = vec![vec![PRESS], vec![PRESS; 20], vec![PRESS], vec![PRESS]];
        let (mut c, mut brain) = adding(&["with a washer"], batches);
        c.send_text("find flats").unwrap();
        assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
        requests(&mut brain);
        let hands_off = Duration::from_millis(200);
        assert!(wait_to_go_on(&mut c, Duration::from_secs(5), hands_off).unwrap());
        let (texts, pictures) = requests(&mut brain);
        assert_eq!(texts, [serde_json::json!({"text": "with a washer", "add": true})]);
        assert_eq!(pictures, 0, "nothing of the user's own work is shown");
        assert!(!c.taken_over());
        // The next key is a takeover again.
        c.set_user_monitor(Box::new(|| vec![PRESS]));
        assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
        assert!(c.can_go_on());
    }

    #[test]
    fn esc_or_time_ends_the_wait_and_esc_never_begins_one() {
        let short = Duration::from_millis(80);
        // Nobody adds anything.
        let (mut c, _brain) = adding(&[], vec![vec![PRESS]]);
        c.send_text("find flats").unwrap();
        c.poll_user().unwrap();
        assert!(!wait_to_go_on(&mut c, short, short).unwrap());
        // Esc twice, also just after the message was sent.
        let (mut c, mut brain) = adding(&["go on"], vec![vec![PRESS], vec![], vec![esc(5.0), esc(5.2)]]);
        c.send_text("find flats").unwrap();
        c.poll_user().unwrap();
        assert!(!wait_to_go_on(&mut c, Duration::from_secs(5), Duration::from_secs(1)).unwrap());
        assert!(c.stopped() && requests(&mut brain).0.len() == 1);
        // The takeover was Esc itself.
        let (mut c, _brain) = adding(&["go on"], vec![vec![esc(5.0)]]);
        c.send_text("find flats").unwrap();
        c.poll_user().unwrap();
        assert!(c.taken_over() && !c.can_go_on());
    }

    #[test]
    fn a_task_that_can_not_go_on_ends_the_run_with_the_brains_words() {
        let (mut c, mut brain) = adding(&[], vec![]);
        c.go_on("go on").unwrap();
        let none = serde_json::json!({"code": "no_task", "message": "Not added: no task is running."});
        update(&mut brain, crate::protocol::ev::ERROR, none);
        let start = Instant::now();
        let outcome = wait_for_task(&mut c, Duration::from_secs(5), || start.elapsed());
        assert_eq!(outcome, Err("Not added: no task is running.".into()));
    }

    #[test]
    fn log_lines_prefix_each_line_and_count_repeats() {
        // public #907: a hidden Private-mode target logs one refusal per
        // capture; the exit print says it once with a count.
        let log = [
            "no frame: NoTargetWindow",
            "no frame: NoTargetWindow",
            "brain error x: y",
            "no frame: NoTargetWindow",
        ];
        assert_eq!(
            log_lines("log", log.map(String::from)),
            [
                "log: no frame: NoTargetWindow (x2)",
                "log: brain error x: y",
                "log: no frame: NoTargetWindow",
            ]
        );
        assert!(log_lines("capture", Vec::new()).is_empty());
    }

    #[test]
    fn a_session_with_an_owner_token_needs_the_brains_matching_proof() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        // `answer`: what the brain puts in owner_proof for the nonce it got.
        let start = |answer: fn(&str, &str) -> Option<String>| {
            let (transport, mut brain) = mem_pair();
            let brain_token = token.clone();
            let brain_side = std::thread::spawn(move || {
                let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                    panic!("no session.create");
                };
                let create: Value = serde_json::from_str(&create).unwrap();
                let data = &create["data"];
                let nonce = data["owner_nonce"].as_str().unwrap().to_string();
                assert_eq!(nonce.len(), 64);
                assert_eq!(
                    data["owner_proof"].as_str().unwrap(),
                    owner::proof(&brain_token, owner::Role::App, &nonce),
                    "the client proves the token, never sends it"
                );
                assert!(!create.to_string().contains(&brain_token));
                let mut created = json!({"session": "s_1", "brain": "test"});
                if let Some(p) = answer(&brain_token, &nonce) {
                    created["owner_proof"] = p.into();
                }
                brain
                    .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                    .unwrap();
            });
            let mut cfg = ClientConfig::new("test");
            cfg.owner_token = Some(token.clone());
            let mut c = Client::new(cfg, transport, fakes::backends(None).0);
            let result = c.start(Duration::from_secs(5)).map(|_| ());
            brain_side.join().unwrap();
            result
        };
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::Brain, n))), Ok(()));
        let not_ours = Err(crate::session::NOT_OURS.to_string());
        assert_eq!(start(|_, _| None), not_ours, "a brain without the token");
        // The app's proof sent back (a replay) is not the brain's.
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::App, n))), not_ours);
    }

    #[test]
    fn nothing_the_brain_sends_before_its_proof_is_acted_on() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        let (transport, mut brain) = mem_pair();
        let brain_token = token.clone();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let nonce = create["data"]["owner_nonce"].as_str().unwrap().to_string();
            // Before session.created: a click, an element query and a
            // question. A brain that is not ours must not get any of them run.
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &click))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let proof = owner::proof(&brain_token, owner::Role::Brain, &nonce);
            let created = json!({"session": "s_1", "brain": "test", "owner_proof": proof});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.owner_token = Some(token);
        cfg.mode = Mode::Background;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
    }

    #[test]
    fn a_brain_that_serves_another_freefall_is_named_plainly() {
        use crate::session::ANOTHER_FREEFALL;
        assert_eq!(exit_code(Err(ANOTHER_FREEFALL.into())), ANOTHER_FREEFALL_EXIT);
        assert_eq!(exit_code(Err("cannot reach the brain: refused".into())), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// What a stub brain received: frames, and the kinds of text messages.
    struct Received {
        frames: usize,
        kinds: Vec<String>,
    }

    /// A WebSocket brain on a free loopback port that answers
    /// `session.created` with `created` and ends any task at once.
    fn stub_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Received>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = Received {
                frames: 0,
                kinds: Vec::new(),
            };
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => got.frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(reply) = reply {
                            ws.send(Message::text(reply)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    fn anthropic_brain() -> serde_json::Value {
        serde_json::json!({
            "session": "s_1", "brain": "freefall/0.2",
            "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off", "voice_local": false
        })
    }

    /// The hooks of a real run, with a consent gate that answers `answers`
    /// in order and records each question.
    fn real_hooks(
        path: &std::path::Path,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.iter().rev().map(|a| a.map(String::from)).collect();
        let gate = consent::Gate::new(
            Some(path.to_path_buf()),
            false,
            Box::new(move |q: &str, _idle: &mut dyn FnMut()| {
                log.borrow_mut().push(q.to_string());
                answers.pop().flatten()
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        (hooks, asked)
    }

    fn consent_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("freefall-runner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(consent::FILE)
    }

    #[test]
    fn a_bare_launch_connects_and_sends_no_frame() {
        // The Linux menu entry runs `freefall` with no arguments: it used to
        // send one full-screen frame before looking at --text.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url])).unwrap();
        let path = consent_file("bare");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
        assert!(asked.borrow().is_empty(), "nothing to consent to");
    }

    #[test]
    fn a_real_run_names_the_recipients_and_waits_for_a_yes_before_the_first_frame() {
        let path = consent_file("ask");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--text", "hi", "--seconds", "5"])).unwrap();

        // No one answers (no terminal): no frame, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert!(err.starts_with("no screen sent"), "{err}");
        assert_eq!(got.frames, 0);
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(asked.borrow()[0].contains("to Anthropic"), "{:?}", asked.borrow());
        assert!(!path.exists());

        // Enter: the frame and the request go out, and the yes is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");

        // The same recipients on the next run: no question.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        assert!(brain.join().unwrap().frames >= 1);
        assert!(asked.borrow().is_empty());

        // A hosted decision model adds OpenAI: ask again before any frame.
        let mut more = anthropic_brain();
        more["decider"] = "openai:gpt-6-luna".into();
        let (url, brain) = stub_brain(more);
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("OpenAI is new"), "{:?}", asked.borrow());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// What [`ping_brain`] saw.
    struct Pinged {
        frames: usize,
        pings: usize,
        pongs: usize,
        /// A ping went unanswered past the brain's timeout, and it closed.
        timed_out: bool,
    }

    /// How often [`ping_brain`] pings, and how long it waits for each pong.
    const PING_EVERY: Duration = Duration::from_millis(200);
    const PONG_WITHIN: Duration = Duration::from_secs(1);

    /// A brain that, like the Python brain's websockets keepalive (a ping
    /// every 20 s, closed when no pong comes within 20 s), pings every
    /// PING_EVERY once the session exists and closes the session with 1011
    /// when a pong takes longer than PONG_WITHIN. It answers like
    /// [`stub_brain`].
    fn ping_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Pinged>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;
        use tungstenite::protocol::CloseFrame;
        use tungstenite::protocol::frame::coding::CloseCode;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            // Non-blocking, never a read timeout (see transport.rs on Windows).
            ws.get_mut().set_nonblocking(true).unwrap();
            let mut got = Pinged {
                frames: 0,
                pings: 0,
                pongs: 0,
                timed_out: false,
            };
            let mut live = false;
            let mut outstanding: Option<Instant> = None;
            let mut last_ping: Option<Instant> = None;
            let end = Instant::now() + Duration::from_secs(20);
            while Instant::now() < end {
                match ws.read() {
                    Ok(Message::Binary(_)) => got.frames += 1,
                    Ok(Message::Pong(_)) => {
                        got.pongs += 1;
                        outstanding = None;
                    }
                    Ok(Message::Text(text)) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let reply = match v["type"].as_str().unwrap_or_default() {
                            ev::SESSION_CREATE => {
                                live = true;
                                Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                            }
                            ev::INPUT_TEXT_APPEND => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        if let Some(reply) = reply {
                            let _ = ws.send(Message::text(reply));
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // Nothing left to read right now: only here can a
                        // ping count as unanswered (a pong already waiting
                        // on the socket is read first, however slow this
                        // thread was scheduled).
                        if live && outstanding.is_some_and(|sent| sent.elapsed() > PONG_WITHIN) {
                            got.timed_out = true;
                            let _ = ws.close(Some(CloseFrame {
                                code: CloseCode::Error,
                                reason: "keepalive ping timeout".into(),
                            }));
                            let _ = ws.flush();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
                if !live {
                    continue;
                }
                if outstanding.is_none() && last_ping.is_none_or(|t| t.elapsed() >= PING_EVERY) {
                    let _ = ws.send(Message::Ping(Vec::new().into()));
                    got.pings += 1;
                    outstanding = Some(Instant::now());
                    last_ping = outstanding;
                }
            }
            got
        });
        (url, handle)
    }

    #[test]
    fn pings_during_a_long_consent_question_keep_the_session_open() {
        // public #2555: on Windows and Linux the session dropped with a
        // keepalive timeout while the consent question waited on stdin
        // (about 40 s, the brain's 20 s ping plus 20 s timeout). Here the
        // user takes 4 s, four times the stub brain's 1 s timeout.
        let path = consent_file("keepalive");
        let (url, brain) = ping_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url, "--text", "hi", "--seconds", "5"])).unwrap();
        let gate = consent::Gate::new(
            Some(path.clone()),
            false,
            Box::new(|_q: &str, idle: &mut dyn FnMut()| {
                let until = Instant::now() + 4 * PONG_WITHIN;
                while Instant::now() < until {
                    idle();
                    std::thread::sleep(Duration::from_millis(5));
                }
                Some("\n".into())
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        let mut out = Vec::new();
        let result = run_with_output("freefall-windows/0.2", &a, fakes::backends(None).0, hooks, |l| {
            out.push(l)
        });
        let got = brain.join().unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        assert_eq!(result, Ok(()), "{out:?}");
        assert!(!got.timed_out, "a ping went unanswered during the question: {out:?}");
        assert!(got.pings >= 5, "the brain pinged {} times", got.pings);
        assert!(
            got.pongs + 1 >= got.pings,
            "{} pongs for {} pings",
            got.pongs,
            got.pings
        );
        assert!(got.frames >= 1, "the run went on after the yes: {out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");
    }

    #[test]
    fn nothing_read_during_the_consent_question_is_acted_on_before_the_yes() {
        // The keepalive reads only hold what arrives: a command sent while
        // the question is open must not run (nor any element table go out)
        // when the user says no.
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("freefall-windows/0.2");
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: FAKE_TARGET,
            name: "Fixture".into(),
        };
        let mut c = Client::new(cfg, transport, backends);
        let created = json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
        brain
            .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 2, &click))
            .unwrap();
        brain
            .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 3, &json!({"query_id": "q_1"})))
            .unwrap();
        let path = consent_file("held");
        let mut gate = consent::Gate::new(
            Some(path.clone()),
            false,
            Box::new(|_q: &str, idle: &mut dyn FnMut()| {
                for _ in 0..5 {
                    idle();
                }
                Some("n\n".into())
            }),
        );
        let err = gate
            .check(&[], &mut |_| {}, &mut || c.keep_alive(Duration::from_millis(20)))
            .unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
        assert_eq!(*h.grabs.borrow(), 0);
        let sent: Vec<_> = std::iter::from_fn(|| brain.recv(Duration::from_millis(20)).ok().flatten())
            .filter(|m| !matches!(m, Incoming::Closed))
            .take(10)
            .collect();
        assert_eq!(sent.len(), 1, "only session.create went out: {sent:?}");
        // What was held is handed to the session loop in order, after a yes.
        assert!(matches!(c.pump(Duration::ZERO), Ok(Some(BrainEvent::Commands(_)))));
        assert!(matches!(c.pump(Duration::ZERO), Ok(Some(BrainEvent::AxQuery(_)))));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_model_key_is_named_before_the_consent_question_and_the_run_goes_on() {
        // public #2555: with no key set, a run asked for consent and captured
        // the screen, and only then said the key was missing. The fix line
        // now comes first; the run goes on, since instant commands need no
        // key (found in review: an early exit broke them).
        for (client, fix) in [
            (
                "freefall-windows/0.2",
                "Missing model key. Set OPENROUTER_API_KEY in your user environment variables",
            ),
            (
                "freefall-linux/0.2",
                "Missing model key. Run export OPENROUTER_API_KEY=<your key>",
            ),
        ] {
            let mut created = anthropic_brain();
            created["missing_key_env"] = "OPENROUTER_API_KEY".into();
            let (url, brain) = stub_brain(created);
            let a = parse_args(&s(&["--brain", &url, "--text", "hi", "--seconds", "5"])).unwrap();
            let path = consent_file("missing-key");
            // One log for what is printed and when the question is asked.
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let asked = seen.clone();
            let gate = consent::Gate::new(
                Some(path.clone()),
                false,
                Box::new(move |_q: &str, _idle: &mut dyn FnMut()| {
                    asked.borrow_mut().push("QUESTION".into());
                    Some("\n".into())
                }),
            );
            let hooks = RunHooks {
                consent: Some(gate),
                ..RunHooks::fake()
            };
            let (backends, h) = fakes::backends(None);
            let printed = seen.clone();
            run_with_output(client, &a, backends, hooks, |l| printed.borrow_mut().push(l)).unwrap();
            let got = brain.join().unwrap();
            let seen = seen.borrow();
            let at = |want: &str| seen.iter().position(|l| l.starts_with(want));
            let fixed = at(fix).unwrap_or_else(|| panic!("{client}: no key fix in {seen:?}"));
            assert!(
                fixed < at("QUESTION").unwrap(),
                "{client}: before the question: {seen:?}"
            );
            assert_eq!(seen.iter().filter(|l| l.starts_with("Missing model key")).count(), 1);
            // The run went on: the frame and the request reached the brain.
            assert!(*h.grabs.borrow() >= 1 && got.frames >= 1, "{client}");
            assert!(got.kinds.iter().any(|k| k == crate::protocol::ev::INPUT_TEXT_APPEND));
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
        // A reported name that is not a plain variable name is never printed.
        assert!(!missing_key_fix("A B; rm", Some("linux")).contains("rm"));
        assert!(missing_key_fix("", Some("windows")).contains("the model API key"));
    }

    #[test]
    fn linux_and_windows_start_private_mode_on_the_apps_display() {
        let platform = |name: &str| ClientConfig::new(name).platform;
        assert!(picks_private_display(platform("freefall-linux/0.2.0").as_deref()));
        assert!(picks_private_display(platform("freefall-windows/0.2.0").as_deref()));
        assert!(!picks_private_display(platform("freefall-macos/0.2.0").as_deref()));
        assert!(!picks_private_display(None));
    }

    #[test]
    fn linux_private_mode_starts_on_the_apps_display_before_it_is_painted() {
        let app = TargetBinding {
            pid: 4242,
            start_time: 7,
        };
        let display = |id, x| DisplayInfo {
            id,
            width_pt: 1280.0,
            height_pt: 800.0,
            scale: 1.0,
            origin: [x, 0.0],
        };
        let displays = [display(1, 0.0), display(2, 1280.0)];
        let on_second = [1400.0, 50.0, 400.0, 300.0];
        // X11 at startup: the window is tracked but not painted yet.
        let unpainted = [WindowInfo {
            owner: app,
            rect: on_second,
            on_screen: false,
        }];
        assert_eq!(
            startup_private_display(Some("linux"), app, &displays, &unpainted),
            Some(2)
        );
        assert_eq!(startup_private_display(Some("linux"), app, &displays, &[]), Some(1));
        // Windows still refuses a target with no visible window.
        assert_eq!(
            startup_private_display(Some("windows"), app, &displays, &unpainted),
            None
        );
        // A window that is on screen picks its display, as before.
        let painted = [WindowInfo {
            owner: app,
            rect: on_second,
            on_screen: true,
        }];
        assert_eq!(
            startup_private_display(Some("linux"), app, &displays, &painted),
            Some(2)
        );
        assert_eq!(
            startup_private_display(Some("windows"), app, &displays, &painted),
            Some(2)
        );
    }

    #[test]
    fn yes_is_a_flag() {
        assert!(parse_args(&s(&["--yes"])).unwrap().yes);
        assert!(!parse_args(&s(&[])).unwrap().yes);
    }

    #[test]
    fn a_refused_request_ends_at_once_with_the_brains_words() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let cases = [
            (
                "freefall-windows/0.2",
                "missing_key",
                "No key for OpenRouter. Run setx OPENROUTER_API_KEY <your key> in a terminal, then start Freefall again.",
            ),
            (
                "freefall-linux/0.2",
                "missing_key",
                "No key for OpenRouter. Run export OPENROUTER_API_KEY=<your key>, then start Freefall from that terminal.",
            ),
            (
                "freefall-linux/0.2",
                "dry_run_only",
                "The demo model only runs in dry run.",
            ),
            (
                "freefall-windows/0.2",
                "bad_config",
                "provider spec 'gemini' needs a model, e.g. gemini:<model>",
            ),
        ];
        for (client, code, message) in cases {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new(client), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            let error = json!({"code": code, "message": message});
            brain.send_text(encode(ev::ERROR, Some("s_1"), 1.0, 2, &error)).unwrap();
            // The clock stands still for a few reads: without the fix the
            // loop waits out the whole budget and says "timed out".
            let budget = Duration::from_secs(30);
            let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, Err(message.to_string()), "{client} {code}");
        }
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    #[test]
    fn a_first_picture_that_was_refused_is_tried_again_at_once() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        // Private mode: the app's window has not drawn itself anew yet.
        let (transport, mut brain) = mem_pair();
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let window = h.windows.replace(Vec::new());
        let mut cfg = ClientConfig::new("test");
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: FAKE_TARGET,
            name: "Fixture".into(),
        };
        let mut c = Client::new(cfg, transport, backends);
        let created = json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        assert!(!c.capture_once().unwrap());
        let start = Instant::now();
        let outcome = wait_for_task(&mut c, Duration::from_millis(500), || {
            if start.elapsed() > Duration::from_millis(100) && h.windows.borrow().is_empty() {
                h.windows.replace(window.clone());
            }
            start.elapsed()
        });
        assert_eq!(outcome, Err(TASK_TIMEOUT.into()));
        assert!(*h.grabs.borrow() > 0, "within half a second: {:?}", c.log);
    }

    /// When pictures are taken, in ms, after an action at 0. `sent(ms)`: what
    /// `took` hears about the one begun then; each takes `cost` ms. Up to 2.6 s.
    fn pictures_after_an_action(cost: u64, sent: impl Fn(u64) -> Option<bool>) -> Vec<u64> {
        let ms = Duration::from_millis;
        // The last slow picture was just before the action.
        let (mut pace, mut at) = (Pace::default(), Vec::new());
        pace.took(ms(990), ms(995), Some(false), false);
        pace.acted(ms(1000), ms(30), 0);
        while pace.due() < ms(3600) {
            let t = pace.due().as_millis() as u64 - 1000;
            at.push(t);
            pace.took(ms(1000 + t), ms(1000 + t + cost), sent(t), false);
        }
        at
    }

    #[test]
    fn pictures_come_quickly_for_as_long_as_the_brain_may_wait_for_one() {
        // Nothing changes: until one began 0.4 s after the action.
        let at = pictures_after_an_action(20, |_| Some(false));
        assert_eq!(at, [30, 70, 110, 150, 190, 230, 270, 310, 350, 390, 430, 1450, 2470]);
        // The screen changed: until one began 0.15 s after that one.
        let at = pictures_after_an_action(20, |t| Some(t == 70));
        assert_eq!(at, [30, 70, 110, 150, 190, 230, 270, 1290, 2310]);
        // A spinner or a video: no longer than any other change.
        let at = pictures_after_an_action(20, |_| Some(true));
        assert_eq!(at, [30, 70, 110, 150, 190, 230, 1250, 2270]);
        // After long typing a busy app may draw for longer.
        let ms = Duration::from_millis;
        let mut pace = Pace::default();
        pace.acted(ms(1000), ms(30), 100);
        pace.acted(ms(1010), ms(30), 0); // Return
        pace.took(ms(1040), ms(1050), Some(true), false);
        pace.took(ms(1690), ms(1695), Some(true), false);
        assert!(pace.quick());
        pace.took(ms(1700), ms(1705), Some(false), false);
        assert!(!pace.quick());
        // No processor is free: until the text stands still, 0.2 s here, as
        // the brain waits for that.
        pace.acted(ms(9000), ms(30), 100);
        for t in (9040..11000).step_by(40) {
            pace.took(ms(t), ms(t + 5), Some(true), true);
            assert!(pace.quick(), "{t}");
        }
        for t in (11000..11160).step_by(40) {
            pace.took(ms(t), ms(t + 5), Some(false), false);
            assert!(pace.quick(), "{t}");
        }
        pace.took(ms(11200), ms(11205), Some(false), false);
        assert!(!pace.quick());
        // A video that never stands still: 4.5 s after the action it is over.
        pace.acted(ms(20000), ms(30), 100_000);
        pace.took(ms(20030), ms(20035), Some(true), true);
        pace.took(ms(24490), ms(24495), Some(true), true);
        assert!(pace.quick());
        pace.took(ms(24500), ms(24505), Some(true), true);
        assert!(!pace.quick());
        // A slow capture still leaves a pause for commands in between, and
        // the last one still began late enough.
        let at = pictures_after_an_action(300, |_| Some(false));
        assert_eq!(at, [30, 340, 650, 1950]);
        let at = pictures_after_an_action(300, |_| Some(true));
        assert_eq!(at, [30, 340, 650, 1950]);
    }

    #[test]
    fn a_picture_that_cannot_be_taken_does_not_end_the_quick_ones() {
        let at = pictures_after_an_action(20, |t| (t > 700).then_some(false));
        assert_eq!(at[16..], [670, 710, 1730], "until one was sent");
        let at = pictures_after_an_action(20, |_| None);
        assert_eq!(at[36..], [1470, 1510, 2530], "as long as the brain waits");
    }

    #[test]
    fn a_later_action_starts_over_and_puts_the_next_picture_off() {
        let ms = Duration::from_millis;
        let mut pace = Pace::default();
        pace.acted(ms(5000), ms(30), 0);
        assert_eq!(pace.due(), ms(5030), "however long ago the last picture was");
        pace.acted(ms(5025), ms(30), 0);
        assert_eq!(pace.due(), ms(5055));
        pace.took(ms(5055), ms(5080), Some(true), false);
        pace.acted(ms(5200), ms(30), 0);
        pace.took(ms(5590), ms(5600), Some(false), false);
        assert!(pace.quick(), "what came before the second action does not count");
        pace.took(ms(5630), ms(5640), Some(false), false);
        assert!(!pace.quick());
        pace.acted(ms(5645), Duration::ZERO, 0);
        assert_eq!(pace.due(), ms(5645), "after a `wait` at once");
    }

    #[test]
    fn a_picture_that_fails_right_after_an_action_does_not_end_the_run() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        // `line` runs in a client whose next pictures are `pictures`. The
        // outcome, the seqs sent after it, the log, how often the elements were read.
        let run = |mode: Mode, line: &str, pictures: &[Result<Vec<u8>, String>], budget: u64| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.mode = mode;
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            h.pictures.borrow_mut().extend(pictures.iter().cloned());
            let cmds = json!({"cmds": [{"cmd_id": "c1", "line": line, "frame_seq": 1, "mode": mode.as_str()}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 1.0, 2, &cmds))
                .unwrap();
            let start = Instant::now();
            let outcome = wait_for_task(&mut c, Duration::from_millis(budget), || start.elapsed());
            let mut seqs = Vec::new();
            while let Ok(Some(m)) = brain.recv(Duration::from_millis(1)) {
                if let Incoming::Binary(b) = m {
                    seqs.push(crate::media::decode(&b).unwrap().2);
                }
            }
            (outcome, seqs, c.log.join("\n"), h.ax_reads.borrow().len())
        };
        let timeout = || Err(TASK_TIMEOUT.to_string());
        let gone = || Err("no target pixels".to_string());

        let mut some = vec![gone()];
        some.extend((0..20).map(|_| Ok(vec![1])));
        let (outcome, seqs, log, reads) = run(Mode::Background, "click 10 10", &some, 1200);
        assert_eq!(outcome, timeout());
        assert_eq!(reads, 2, "at the start, and once for the changed picture");
        // About 0.1 to 0.25 s after the click, then none for a second.
        assert!((2..=6).contains(&seqs.len()), "{seqs:?}");
        assert!(
            log.contains("no frame right after an action: no target pixels"),
            "{log}"
        );
        // Nothing is posted in dry run, so nothing is hurried.
        let (outcome, seqs, ..) = run(Mode::DryRun, "click 10 10", &[], 500);
        assert_eq!((outcome, seqs), (timeout(), vec![1]));
        // The model waited to see what comes next; a note changes nothing.
        let (_, seqs, ..) = run(Mode::Background, "wait 100", &[], 500);
        assert!(seqs.len() > 2, "{seqs:?}");
        let (_, seqs, ..) = run(Mode::Background, "say \"hi\"", &[], 500);
        assert_eq!(seqs, [1]);
        // A screen that stays away still ends the run.
        let all: Vec<_> = (0..40).map(|_| gone()).collect();
        let (outcome, ..) = run(Mode::Background, "click 10 10", &all, 5000);
        assert_eq!(outcome, gone().map(|_: Vec<u8>| ()));
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(
            parse_args(&s(&["--mode", "background"]))
                .unwrap_err()
                .contains("--private"),
            "full screen binds no app, so background could never act"
        );
        for mode in ["dry-run", "guide"] {
            assert!(parse_args(&s(&["--mode", mode])).is_ok(), "{mode} needs no --private");
        }
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }

    #[test]
    fn only_a_client_with_a_consent_step_parses_drive() {
        let drive = parse_args_full(&s(&["--mode", "drive", "--text", "hi"])).unwrap();
        assert_eq!((drive.mode, drive.seconds), (Mode::Drive, DRIVE_SECONDS));
        let args = s(&["--seconds", "7", "--mode", "drive", "--text", "hi"]);
        assert_eq!(parse_args_full(&args).unwrap().seconds, 7, "in either order");
        assert_eq!(parse_args_full(&s(&["--text", "hi"])).unwrap().seconds, SECONDS);
        assert!(parse_args_full(&s(&["--mode", "drive", "--fake"])).is_err());
    }

    #[test]
    fn drive_connects_only_after_a_typed_yes_on_every_run() {
        let a = |url: &str| {
            let mut a = parse_args_full(&s(&["--brain", url, "--text", "hi", "--mode", "drive", "--yes"])).unwrap();
            a.seconds = 5;
            a
        };
        let gate = |answer: Option<&'static str>| {
            consent::DriveGate::new(
                "Real mouse.",
                Box::new(move |_: &str, _idle: &mut dyn FnMut()| answer.map(String::from)),
            )
        };
        // Nothing listens on this address: a run that got past the question
        // would fail to connect instead.
        for answer in [
            None,
            Some("\n"),
            Some("y\n"),
            Some("no\n"),
            Some("yes please\n"),
            Some(""),
        ] {
            let hooks = RunHooks {
                drive: Some(gate(answer)),
                ..RunHooks::fake()
            };
            let err = run_with("test", &a("ws://127.0.0.1:1/x"), fakes::backends(None).0, hooks).unwrap_err();
            assert!(err.starts_with("drive mode n"), "{answer:?}: {err}");
        }
        let err = run_with(
            "test",
            &a("ws://127.0.0.1:1/x"),
            fakes::backends(None).0,
            RunHooks::fake(),
        )
        .unwrap_err();
        assert!(err.contains("consent step"), "{err}");
        let (url, brain) = stub_brain(anthropic_brain());
        let hooks = RunHooks {
            drive: Some(gate(Some(" YES \n"))),
            ..RunHooks::fake()
        };
        let out = run_with("test", &a(&url), fakes::backends(None).0, hooks).unwrap();
        assert!(out[0].contains("this run only"), "{out:?}");
        assert!(brain.join().unwrap().frames >= 1);
    }

    #[test]
    fn time_the_user_takes_to_answer_is_not_the_tasks() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        c.set_confirmer(Box::new(fakes::FakeConfirmer::default()));
        let say = |brain: &mut crate::transport::MemTransport, id, kind, data| {
            brain.send_text(encode(kind, Some("s_1"), 0.0, id, &data)).unwrap();
        };
        say(
            &mut brain,
            1,
            ev::SESSION_CREATED,
            json!({"session": "s_1", "brain": "t"}),
        );
        c.start(Duration::from_secs(1)).unwrap();
        let q = json!({"confirm_id": "k", "summary": "x", "countdown_s": 60.0});
        say(&mut brain, 2, ev::CONFIRM_REQUEST, q);
        c.pump(Duration::from_secs(1)).unwrap();
        assert!(c.asking());
        // Ten seconds pass per look, with a budget of five.
        let mut t = Duration::ZERO;
        let mut looks = 0;
        let outcome = wait_for_task(&mut c, Duration::from_secs(5), || {
            t += Duration::from_secs(10);
            looks += 1;
            if looks == 6 {
                say(&mut brain, 3, ev::LABEL_UPDATED, json!({"label": "Working"}));
            }
            t
        });
        assert_eq!(outcome, Err(TASK_TIMEOUT.into()));
        assert!(looks > 6, "it waited while the question was open: {looks}");
    }

    #[test]
    fn only_the_users_task_ends_the_run_and_its_result_is_told() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let told = |tasks: &[serde_json::Value], said: Option<&str>| {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
            let mut send = |id, kind, data| {
                brain.send_text(encode(kind, Some("s_1"), 0.0, id, &data)).unwrap();
            };
            send(1, ev::SESSION_CREATED, json!({"session": "s_1", "brain": "t"}));
            if let Some(text) = said {
                send(2, ev::SAY, json!({ "text": text }));
            }
            for (i, task) in tasks.iter().enumerate() {
                send(i as u64 + 3, ev::TASK_UPDATED, task.clone());
            }
            c.start(Duration::from_secs(1)).unwrap();
            let mut t = Duration::ZERO;
            let outcome = wait_for_task(&mut c, Duration::from_secs(5), || {
                t += Duration::from_millis(50);
                t
            });
            (outcome, last_words(&c))
        };
        let part = json!({"task_id": 2, "title": "a part", "state": "done", "origin": "model", "notes": ["part"]});
        let whole =
            json!({"task_id": 1, "title": "all", "state": "done", "origin": "user", "notes": ["a note", "found 10"]});
        assert_eq!(told(std::slice::from_ref(&part), None).0, Err(TASK_TIMEOUT.into()));
        assert_eq!(
            told(&[part, whole.clone()], None),
            (Ok(()), vec!["result: found 10".to_string()])
        );
        // A question is the task's last note as well: told once.
        assert_eq!(
            told(&[whole], Some("found 10")),
            (Ok(()), vec!["say: found 10".to_string()])
        );
        // An older brain names neither.
        let old = json!({"task_id": 1, "title": "all", "state": "done"});
        assert_eq!(told(&[old], None), (Ok(()), vec![]));
    }
}
