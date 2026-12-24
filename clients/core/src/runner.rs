//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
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
//! exist. A client without a confirmer (`RunHooks::confirmer`) denies every
//! confirmation.

use std::time::{Duration, Instant};

use crate::backend::{Backends, Confirmer, Voice};
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::session::{ANOTHER_FREEFALL, Client, ClientConfig, UserMonitor};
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
    /// Record the request instead of `--text` (a client with a microphone).
    pub voice: bool,
}

impl Args {
    /// Whether this run asks for something; without, it only checks the
    /// connection.
    pub fn has_request(&self) -> bool {
        self.text.is_some() || self.voice
    }
}

/// `--seconds` when not given; drive waits for a person's answers too.
const SECONDS: u64 = 30;
const DRIVE_SECONDS: u64 = 600;

/// The arguments of a client without a drive consent step: drive is refused.
pub fn parse_args(args: &[String]) -> Result<Args, String> {
    parse(args, false)
}

/// The arguments of a client that asks for drive consent (`RunHooks::drive`),
/// whose input backend follows the drive rules, and that has a microphone
/// (`RunHooks::voice`).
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
        voice: false,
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
            "--voice" if full => a.voice = true,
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
    if a.voice && a.text.is_some() {
        return Err("--voice and --text are two ways to say the request: use one".into());
    }
    if a.voice && a.fake {
        return Err("--fake has no microphone: use --text".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] [--seconds N] [--yes] [--show-password-managers]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, a
/// scripted demo model was asked to act outside dry-run, or the model spec
/// can never work (a vendor with no model, public #2487).
const REFUSED_REQUEST: [&str; 3] = ["missing_key", "dry_run_only", "bad_config"];
/// Brain errors that end a spoken request before any task exists.
const REFUSED_SPEECH: [&str; 3] = ["audio", "audio_empty", "audio_busy"];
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
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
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
    /// Asks the user the safety gate's questions. None: every answer is no.
    pub confirmer: Option<Box<dyn Confirmer>>,
    /// The drive consent step, before anything connects. Drive without it is
    /// refused.
    pub drive: Option<consent::DriveGate>,
    /// Records the request of a `--voice` run.
    pub voice: Option<Box<dyn Voice>>,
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
            voice: None,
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
    cfg.mode = a.mode;
    cfg.hide_password_managers = !a.show_password_managers;
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if cfg.platform.as_deref() == Some("windows") {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => private_display(hooks.target, displays, &backends.capture.windows())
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
    // A brain that just started may be loading a speech model from a slow
    // disk, and answers nobody meanwhile. No brain at all still fails at once.
    let t = WsTransport::connect(&a.brain, Duration::from_secs(60))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(confirmer) = hooks.confirmer {
        c.set_confirmer(confirmer);
    }
    let created = c.start(Duration::from_secs(5)).map_err(|e| {
        // The brain refuses drive to a program that did not start it.
        if c.log.iter().any(|l| l.contains("drive requires explicit app consent")) {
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
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened.
    if !a.has_request() {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    }
    // Before any question: speech the brain can not hear is not recorded.
    let speech_to = if a.voice {
        disclosure::speech_recipient(&created, &disclosure::env_base_url)?
    } else {
        None
    };
    // Real runs: the user accepts the recipients before the first frame.
    if let Some(gate) = &mut hooks.consent {
        // A brain on another machine receives the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&a.brain));
        gate.check(&recipients, &mut output)?;
        if a.voice {
            // On another machine the brain hears it first.
            let whom = disclosure::brain_recipient(&a.brain).or(speech_to);
            gate.check_microphone(whom.as_deref(), &mut output)?;
        }
    }
    // Before the screen: a request that fails sends no frame.
    if a.voice {
        let mic = hooks.voice.as_mut().ok_or("this client has no microphone")?;
        if !record(&mut c, mic.as_mut(), &mut output)? {
            output("stopped: you stopped it (Esc twice, or the stop command)".into());
            return Ok(());
        }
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
    // The first turn may type at once.
    c.report_focus()?;
    match &a.text {
        Some(text) => c.send_text(text)?,
        None => c.end_audio()?,
    }
    let start = Instant::now();
    let outcome = wait_for_task(&mut c, Duration::from_secs(a.seconds), || start.elapsed());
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
    for s in &c.said {
        output(format!("say: {s}"));
    }
    if c.stopped() {
        output("stopped: you stopped it (Esc twice, or the stop command)".into());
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
    // confirmations and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    outcome
}

/// 40 ms of PCM16 at 24 kHz, and the most the brain takes (120 s) less a
/// second to spare.
const AUDIO_CHUNK: usize = 1920;
const MAX_AUDIO: usize = 119 * 24_000 * 2;

/// Record and send the spoken request. False: the user stopped with Esc
/// twice. On a stop or an error the brain gets no `input.audio.end`, and it
/// transcribes nothing.
fn record<T: Transport>(
    c: &mut Client<T>,
    mic: &mut dyn Voice,
    output: &mut dyn FnMut(String),
) -> Result<bool, String> {
    mic.start()?;
    output("recording: say what you want, then press Enter".into());
    let mut waiting: Vec<u8> = Vec::new();
    let mut sent = 0;
    loop {
        let heard = mic.poll()?;
        waiting.extend(heard.pcm);
        let full = sent + waiting.len() >= MAX_AUDIO;
        if full {
            waiting.truncate(MAX_AUDIO - sent);
        }
        let done = heard.done || full;
        while waiting.len() >= AUDIO_CHUNK || (done && waiting.len() >= 2) {
            // Whole samples only: half of one at the very end is dropped.
            let n = AUDIO_CHUNK.min(waiting.len() / 2 * 2);
            c.send_audio(&waiting[..n])?;
            waiting.drain(..n);
            sent += n;
        }
        if done {
            output(if full && !heard.done {
                "recording: two minutes is the most Freefall takes, so it ended here".into()
            } else {
                format!("recording: {:.1} s sent", sent as f64 / 48_000.0)
            });
            return Ok(true);
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(false);
        }
        // The brain may close the session, and a stop must not wait.
        c.pump(Duration::from_millis(20))?;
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

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    let mut any_task = false;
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
        c.report_focus()?;
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        match event {
            Some(BrainEvent::TaskUpdated(t)) => {
                any_task = true;
                match t.state.as_str() {
                    "done" => return Ok(()),
                    "stopped" => return Err("task stopped".into()),
                    _ => {}
                }
            }
            Some(BrainEvent::Error(e)) if c.spoke() && REFUSED_SPEECH.contains(&e.code.as_str()) => {
                return Err(e.message);
            }
            // The user said "stop": the brain pauses, and there is no task.
            Some(BrainEvent::Label(l)) if c.spoke() && !any_task && l.label == "Paused" => return Ok(()),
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
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            // confirmation. A brain that is not ours must not get any of them run.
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
        cfg.confirm = crate::safety::ConfirmPolicy::Approve;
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
        /// The size of each piece of sound.
        audio: Vec<usize>,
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
                audio: Vec::new(),
                kinds: Vec::new(),
            };
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(b) => match crate::media::decode(&b).unwrap() {
                        (crate::media::MediaKind::AudioIn, _, _, pcm) => got.audio.push(pcm.len()),
                        _ => got.frames += 1,
                    },
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND | ev::INPUT_AUDIO_END => {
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
            Box::new(move |q: &str| {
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

        // A hosted safety check adds OpenAI: ask again before any frame.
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
            consent::DriveGate::new("Real mouse.", Box::new(move |_: &str| answer.map(String::from)))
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

    fn heard(bytes: usize, done: bool) -> Result<crate::backend::Heard, String> {
        Ok(crate::backend::Heard {
            pcm: vec![1; bytes],
            done,
        })
    }

    /// A `--voice` run against a brain with this speech-to-text.
    fn speak(
        stt: serde_json::Value,
        pieces: Vec<Result<crate::backend::Heard, String>>,
        user: UserMonitor,
    ) -> (Result<(), String>, Vec<String>, Received) {
        let mut created = anthropic_brain();
        created["stt"] = stt;
        let (url, brain) = stub_brain(created);
        let a = parse_args_full(&s(&["--brain", &url, "--voice", "--seconds", "5"])).unwrap();
        let hooks = RunHooks {
            voice: Some(Box::new(fakes::FakeVoice(pieces))),
            user_events: user,
            ..RunHooks::fake()
        };
        let mut out = Vec::new();
        let result = run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l));
        (result, out, brain.join().unwrap())
    }

    fn nobody() -> UserMonitor {
        Box::new(Vec::new)
    }

    #[test]
    fn a_spoken_request_goes_out_in_whole_samples_and_then_the_screen() {
        // Odd pieces, as a pipe hands them over.
        let pieces = vec![heard(3, false), heard(0, false), heard(4000, false), heard(8, true)];
        let (result, out, got) = speak("openai:whisper".into(), pieces, nobody());
        assert_eq!(result, Ok(()), "{out:?}");
        assert_eq!(got.audio, [1920, 1920, 170], "half a sample at the end is dropped");
        assert_eq!(got.kinds.last().unwrap(), crate::protocol::ev::INPUT_AUDIO_END);
        assert!(!got.kinds.contains(&crate::protocol::ev::INPUT_TEXT_APPEND.to_string()));
        assert!(got.frames >= 1);
    }

    #[test]
    fn a_recording_ends_at_the_brains_limit() {
        let (result, out, got) = speak("whisper".into(), vec![heard(MAX_AUDIO + 9000, false)], nobody());
        assert_eq!(result, Ok(()));
        assert_eq!(got.audio.iter().sum::<usize>(), MAX_AUDIO);
        assert!(out.iter().any(|l| l.contains("two minutes")), "{out:?}");
    }

    #[test]
    fn speech_that_fails_or_is_stopped_is_never_transcribed() {
        let end = crate::protocol::ev::INPUT_AUDIO_END.to_string();
        // The recorder dies in the middle.
        let pieces = vec![heard(4000, false), Err("unplugged".into())];
        let (result, _, got) = speak("whisper".into(), pieces, nobody());
        assert_eq!(result, Err("unplugged".into()));
        assert!(!got.kinds.contains(&end) && got.frames == 0, "no screen either");
        // Esc twice in the middle.
        let esc = |t| crate::safety::UserEvent {
            kind: crate::safety::UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        let stop: UserMonitor = Box::new(move || vec![esc(1.0), esc(1.2)]);
        let (result, out, got) = speak("whisper".into(), vec![heard(4000, false)], stop);
        assert_eq!(result, Ok(()));
        assert!(out.iter().any(|l| l.starts_with("stopped")), "{out:?}");
        assert!(!got.kinds.contains(&end) && got.frames == 0);
        // Speech-to-text is off: nothing is recorded (this voice would panic).
        for off in ["off", "none", " "] {
            let (result, _, got) = speak(off.into(), vec![], nobody());
            assert_eq!(result, Err(disclosure::SPEECH_OFF.into()));
            assert!(got.audio.is_empty());
        }
    }

    #[test]
    fn voice_needs_a_client_with_a_microphone_and_no_other_request() {
        assert!(parse_args(&s(&["--voice"])).is_err());
        let a = parse_args_full(&s(&["--voice"])).unwrap();
        assert!(a.voice && a.has_request());
        assert!(parse_args_full(&s(&["--voice", "--text", "hi"])).is_err());
        assert!(parse_args_full(&s(&["--voice", "--fake"])).is_err());
        assert!(!parse_args_full(&[]).unwrap().has_request());
    }

    #[test]
    fn what_the_brain_says_about_speech_ends_the_wait() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let wait = |spoken: bool, kind: &str, data: serde_json::Value| {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            if spoken {
                c.send_audio(&[0, 0]).unwrap();
                c.end_audio().unwrap();
            }
            brain.send_text(encode(kind, Some("s_1"), 1.0, 2, &data)).unwrap();
            let budget = Duration::from_secs(30);
            let mut clock = [0; 6].into_iter().map(Duration::from_secs);
            wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget))
        };
        let error = json!({"code": "audio", "message": "No speech heard"});
        assert_eq!(wait(true, ev::ERROR, error.clone()), Err("No speech heard".into()));
        assert_eq!(
            wait(true, ev::LABEL_UPDATED, json!({"label": "Paused"})),
            Ok(()),
            "said stop"
        );
        let timed_out = Err(TASK_TIMEOUT.into());
        assert_eq!(wait(false, ev::LABEL_UPDATED, json!({"label": "Paused"})), timed_out);
        assert_eq!(wait(false, ev::ERROR, error), timed_out);
    }
}
