//! Drive mode against a real X server and a GTK app: what the app received is
//! read from the app, not from what Freefall says it sent. Run by
//! `clients/linux/scripts/e2e.sh`; skipped unless FREEFALL_LINUX_E2E=1.
//!
//! Everything happens on the script's own virtual X server and session bus.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Confirmer, Input};
use freefall_client_core::lines;
use freefall_client_core::plan::{Mapping, plan};
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::{ConfirmRequest, Mode};
use freefall_client_core::question::Questions;
use freefall_client_core::safety::{UserEvent, UserEventKind};
use freefall_linux::confirm::{Desktop, X11Windows};
use freefall_linux::drive;
use freefall_linux::monitor::{ChannelMonitor, Posted, Signal};
use freefall_linux::proc::ProcProbe;
use freefall_linux::x11::{X11, XTestInput};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, PropMode,
    WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;

struct Fixture {
    child: Child,
    status: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scratch() -> PathBuf {
    PathBuf::from(std::env::var_os("FREEFALL_FIXTURE_STATUS").unwrap())
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Start a Python fixture and wait for its READY line.
fn start(script: &str, args: &[&str], file: PathBuf) -> Fixture {
    let python = std::env::var("FIXTURE_PYTHON").unwrap_or("/usr/bin/python3".into());
    let mut child = Command::new(python)
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(script))
        .arg(&file)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "READY", "{script}");
    Fixture { child, status: file }
}

impl Fixture {
    fn read(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.status).unwrap()).unwrap()
    }

    /// The middle of a control, on the screen.
    fn middle(&self, label: &str) -> (i64, i64) {
        let v = self.read();
        let at: Vec<i64> = v["at"][label]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_i64().unwrap())
            .collect();
        (at[0] + at[2] / 2, at[1] + at[3] / 2)
    }

    fn wait(&self, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let v = self.read();
            if ok(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {v}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn binding(&self) -> TargetBinding {
        let pid = self.child.id();
        TargetBinding {
            pid,
            start_time: ProcProbe.start_time(pid).unwrap(),
        }
    }
}

const SCREEN: Mapping = Mapping {
    region: [0.0, 0.0, 1280.0, 800.0],
    frame: [1280, 800],
};

fn post(input: &mut XTestInput, line: &str, target: Option<TargetBinding>) -> Result<(), String> {
    let events = plan(&lines::parse(line).unwrap(), &SCREEN).unwrap();
    input
        .post(&events, Mode::Drive, target)
        .map(|via| assert_eq!(via, "hid-events"))
}

fn go(input: &mut XTestInput, line: &str) {
    post(input, line, None).unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn setxkbmap(args: &[&str]) {
    assert!(
        Command::new("setxkbmap").args(args).status().unwrap().success(),
        "{args:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
}

/// Another client's key, as if the user pressed it.
fn user_key(conn: &impl Connection, code: u8, press: bool) {
    let kind = if press { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT };
    conn.xtest_fake_input(kind, code, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.get_input_focus().unwrap().reply().unwrap(); // a round trip: it arrived
}

fn click(input: &mut XTestInput, at: (i64, i64)) {
    go(input, &format!("click {} {}", at.0, at.1));
}

#[test]
fn drive_end_to_end() {
    if std::env::var("FREEFALL_LINUX_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: run clients/linux/scripts/e2e.sh (sets FREEFALL_LINUX_E2E=1)");
        return;
    }
    let app = start(
        "gtk_fixture.py",
        &[
            "--name",
            "freefall-drive",
            "--color",
            "#208040",
            "--at",
            "760",
            "380",
            "--drag",
        ],
        scratch().join("drive.json"),
    );
    let target = app.binding();
    let x = X11::connect().unwrap();
    // No window manager here: give the window the keyboard ourselves.
    let window = x.list().into_iter().rev().find(|w| w.pid == Some(target.pid)).unwrap();
    x.activate(window.id).unwrap();
    assert!(x.active().is_some());

    let (monitor, user) = ChannelMonitor::new();
    let keyboard = x.key_map().unwrap();
    let mut input = XTestInput::new(X11::connect().unwrap(), monitor.input_count(), Posted::default()).unwrap();

    // 1. A click, and text no single layout has.
    click(&mut input, app.middle("button"));
    app.wait("the click", |v| v["pressed"] == 1);
    let name = app.middle("name");
    let clear = |input: &mut XTestInput| {
        click(input, name);
        go(input, "press control+a");
        go(input, "press del");
        app.wait("the empty field", |v| v["name"] == "");
    };
    let types = |input: &mut XTestInput, text: &str, how: &str| {
        clear(input);
        go(input, &format!("type {}", serde_json::to_string(text).unwrap()));
        app.wait(&format!("{text:?} {how}"), |v| v["name"] == text);
    };
    types(&mut input, "Hello, World! {[|\\~@#$%^&*]} \"q\"", "in the us layout");
    types(&mut input, "Grüße, Ωmega 日本 👍 Привет", "borrowing keys");
    // More different characters than the keyboard has spare keys, twice each.
    let many: String = (0..90).map(|i| char::from_u32(0x4e00 + i * 7).unwrap()).collect();
    types(
        &mut input,
        &format!("{many}{many}"),
        "borrowing more keys than there are",
    );
    // The same while the app stops, again and again, for longer than it takes
    // to use all spare keys up: it reads the keys late, but as they were.
    let pid = target.pid.to_string();
    let signal = |name: &str| assert!(Command::new("kill").args([name, &pid]).status().unwrap().success());
    clear(&mut input);
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..4 {
                signal("-STOP");
                std::thread::sleep(Duration::from_millis(1500));
                signal("-CONT");
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        go(&mut input, &format!("type {}", serde_json::to_string(&many).unwrap()));
    });
    app.wait("the characters a slow app reads late", |v| v["name"] == many.as_str());
    // One that does not come back: typing stops, and says why.
    clear(&mut input);
    signal("-STOP");
    let line = format!("type {}", serde_json::to_string(&many).unwrap());
    let error = post(&mut input, &line, None).unwrap_err();
    signal("-CONT");
    assert!(error.contains("does not respond"), "{error}");
    // Qt 5 answers with another event mask than GTK. It is not taken for hung.
    let (qt, screen) = x11rb::connect(None).unwrap();
    let root = qt.setup().roots[screen].root;
    let atom = |name: &[u8]| qt.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let (protocols, ping) = (atom(b"WM_PROTOCOLS"), atom(b"_NET_WM_PING"));
    let own = qt.generate_id().unwrap();
    let (kind, plain) = (WindowClass::INPUT_OUTPUT, Default::default());
    qt.create_window(0, own, root, 0, 0, 50, 50, 0, kind, 0, &plain)
        .unwrap();
    qt.change_property32(PropMode::REPLACE, own, protocols, AtomEnum::ATOM, &[ping])
        .unwrap();
    qt.map_window(own).unwrap().check().unwrap();
    x.activate(own).unwrap();
    let done = AtomicBool::new(false);
    let typed = std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                while let Some(Event::ClientMessage(mut m)) = qt.poll_for_event().unwrap() {
                    m.window = root;
                    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT;
                    qt.send_event(false, root, mask, m).unwrap().check().unwrap();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let typed = post(&mut input, &line, None);
        done.store(true, Ordering::Relaxed);
        typed
    });
    assert_eq!(typed, Ok(()));
    drop(qt);
    x.activate(window.id).unwrap();

    // 2. Other layouts and Caps Lock: the same text.
    let (conn, _) = x11rb::connect(None).unwrap();
    setxkbmap(&["-layout", "de"]);
    types(&mut input, "yz YZ -/ß {€} @", "in the German layout");
    // Both layouts; Caps Lock switches between them. The second is active.
    setxkbmap(&["-layout", "us,ru", "-option", "grp:caps_toggle"]);
    let switch = x.key_map().unwrap().codes(0xfe08)[0]; // ISO_Next_Group
    user_key(&conn, switch, true);
    user_key(&conn, switch, false);
    assert_eq!(x.key_map().unwrap().group, 1);
    types(&mut input, "Hello привет 12;,", "with the Russian layout active");
    user_key(&conn, switch, true);
    user_key(&conn, switch, false);
    // The fourth of four: the core protocol lists only two, and shortcuts
    // (`clear` presses Ctrl+A) still need the real Ctrl.
    setxkbmap(&["-layout", "us,ru,de,fr", "-option", "grp:caps_toggle"]);
    for _ in 0..3 {
        user_key(&conn, switch, true);
        user_key(&conn, switch, false);
    }
    assert_eq!(x.key_map().unwrap().group, 3);
    types(&mut input, "Hello wörld aA 1!", "with the fourth layout active");
    user_key(&conn, switch, true);
    user_key(&conn, switch, false);
    setxkbmap(&["-layout", "us", "-option", ""]);
    let caps = x.key_map().unwrap().codes(0xffe5)[0];
    user_key(&conn, caps, true);
    user_key(&conn, caps, false);
    assert!(x.key_map().unwrap().caps_lock);
    types(&mut input, "aBc 1! é É", "with Caps Lock on");
    user_key(&conn, caps, true);
    user_key(&conn, caps, false);

    // 3. The user holds Shift: nothing starts, and what the agent holds
    //    itself does not count.
    let shift = x.key_map().unwrap().codes(0xffe1)[0];
    user_key(&conn, shift, true);
    let held = post(&mut input, "click 5 5", None);
    user_key(&conn, shift, false);
    assert_eq!(held, Err(drive::USER_HOLDS_MODIFIER.into()));
    types(&mut input, "one two", "to select");
    go(&mut input, "hold shift");
    go(&mut input, "press home");
    assert_eq!(input.held(), ["shift"]);
    go(&mut input, "release shift");
    go(&mut input, "press backspace");
    app.wait("Shift+Home selected it all", |v| v["name"] == "");

    // 4. The user touches a key while a long text goes out: it ends there.
    clear(&mut input);
    let typed = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(400));
            user.send(Signal::User(UserEvent {
                kind: UserEventKind::KeyDown { escape: false },
                tag: 0,
                t: 0.0,
            }))
            .unwrap();
        });
        post(&mut input, &format!("type \"{}\"", "a".repeat(500)), None)
    });
    assert_eq!(typed, Err(drive::INTERRUPTED.into()));
    std::thread::sleep(Duration::from_millis(200));
    let got = app.read()["name"].as_str().unwrap().len();
    assert!((5..200).contains(&got), "{got} of 500 characters went out");
    clear(&mut input);

    // 5. A drag the app can follow, then one that a stop ends: the button
    //    goes up where it went down, so nothing is dropped.
    let (ax, ay) = app.middle("area");
    let mouse = |v: &Value| v["mouse"].as_array().unwrap().clone();
    go(&mut input, &format!("move {} {ay}", ax - 100));
    go(&mut input, "hold mouse");
    go(&mut input, &format!("move {} {ay}", ax + 100));
    go(&mut input, "release mouse");
    let v = app.wait("the drop", |v| mouse(v).last().is_some_and(|m| m[0] == "up"));
    let steps = mouse(&v).iter().filter(|m| m[0] == "move" && m[3] == true).count();
    assert!(steps >= 5, "the app saw the drag move: {v}");
    assert_eq!(mouse(&v).last().unwrap()[1], ax + 100);
    go(&mut input, &format!("move {} {ay}", ax - 100));
    go(&mut input, "hold mouse");
    go(&mut input, &format!("move {} {ay}", ax + 100));
    assert_eq!(input.let_go().unwrap(), ["mouse_left"]);
    assert!(input.held().is_empty());
    let downs = |v: &Value| mouse(v).iter().filter(|m| m[0] == "up").count();
    let v = app.wait("the stop", |v| downs(v) == 2);
    assert_eq!(mouse(&v).last().unwrap()[1], ax - 100, "let go where it began: {v}");

    // 6. A password field takes keys like any other.
    let chars = app.read()["password_chars"].as_u64().unwrap();
    click(&mut input, app.middle("password"));
    app.wait("the password focus", |v| v["focus"] == "Password");
    go(&mut input, "type \"x9\"");
    app.wait("the password", |v| v["password_chars"] == chars + 2);

    // 7. Private mode: only on that app's windows, only while it is in front.
    let other = freefall_linux::proc::ProcProbe
        .start_time(std::process::id())
        .map(|start_time| TargetBinding {
            pid: std::process::id(),
            start_time,
        });
    let (bx, by) = app.middle("button");
    let on_button = format!("click {bx} {by}");
    assert_eq!(post(&mut input, &on_button, other), Err(drive::OFF_TARGET.into()));
    assert_eq!(post(&mut input, "press a", other), Err(drive::OFF_TARGET.into()));
    assert_eq!(
        post(&mut input, "click 3 3", Some(target)),
        Err(drive::OFF_TARGET.into())
    );
    post(&mut input, &on_button, Some(target)).unwrap();
    app.wait("the click in Private mode", |v| v["pressed"] == 2);

    // 8. The question: a notification with exactly its text, Yes and No. The
    //    answer gives the keyboard back to the window that had it.
    clear(&mut input);
    const QUESTION: &str = "Delete <b>3</b> (old) \"reports\" & go on?";
    let front = x.active();
    let service = start("notify_fixture.py", &[], scratch().join("notify.log"));
    let answers = scratch().join("notify.log.answer");
    let ask = |word: &str| {
        std::fs::write(&answers, word).unwrap();
        let mut n = Questions::new(
            Box::new(Desktop::connect().unwrap()),
            Some(Box::new(X11Windows(X11::connect().unwrap()))),
        );
        n.ask(&ConfirmRequest {
            confirm_id: "k".into(),
            cmd_id: None,
            summary: QUESTION.into(),
            countdown_s: 60.0,
        })
        .unwrap();
        // As when the user clicks the notification: the window loses it.
        conn.set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_ne!(x.active(), front);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(yes) = n.answer().unwrap() {
                return Some((yes, x.active() == front));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        None
    };
    assert_eq!(ask("yes"), Some((true, true)));
    go(&mut input, "type \"y\"");
    app.wait("a key right after the yes", |v| v["name"] == "y");
    assert_eq!(ask("no"), Some((false, true)));
    assert_eq!(ask("close"), Some((false, true)));
    assert_eq!(ask("nothing"), None);
    x.activate(front.unwrap()).unwrap();
    let log = std::fs::read_to_string(&service.status).unwrap();
    let shown: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(
        shown[0]["body"],
        "Delete &lt;b&gt;3&lt;/b&gt; (old) \"reports\" &amp; go on?"
    );
    assert_eq!(shown[0]["actions"], serde_json::json!(["yes", "Yes", "no", "No"]));
    assert_eq!(shown[0]["urgency"], 2);
    assert_eq!(
        shown.last().unwrap()["closed"],
        4,
        "an unanswered question leaves the screen"
    );

    // 9. A stop is gone: nothing goes out any more. Then the keyboard is as
    //    it was before the run.
    drop(user);
    assert_eq!(post(&mut input, "press a", None), Err(drive::INTERRUPTED.into()));
    drop(input);
    let after = x.key_map().unwrap();
    assert_eq!(after.spare(), keyboard.spare(), "every borrowed key was given back");
}

/// Private mode: another window takes the keyboard while a text goes out, each
/// time at another moment between two letters. It gets none of them.
#[test]
fn no_letter_reaches_a_window_that_takes_the_keyboard() {
    if std::env::var("FREEFALL_LINUX_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: run clients/linux/scripts/e2e.sh (sets FREEFALL_LINUX_E2E=1)");
        return;
    }
    let args = ["--name", "freefall-front", "--color", "#802040", "--at", "40", "380"];
    let app = start("gtk_fixture.py", &args, scratch().join("front.json"));
    let target = app.binding();
    let x = X11::connect().unwrap();
    let window = x.list().into_iter().rev().find(|w| w.pid == Some(target.pid)).unwrap();
    let (other, screen) = x11rb::connect(None).unwrap();
    let own = other.generate_id().unwrap();
    let keys = CreateWindowAux::new().event_mask(EventMask::KEY_PRESS);
    let (root, kind) = (other.setup().roots[screen].root, WindowClass::INPUT_OUTPUT);
    other
        .create_window(0, own, root, 0, 0, 50, 50, 0, kind, 0, &keys)
        .unwrap();
    other.map_window(own).unwrap().check().unwrap();
    let (monitor, _user) = ChannelMonitor::new();
    let mut input = XTestInput::new(X11::connect().unwrap(), monitor.input_count(), Posted::default()).unwrap();
    let (mut refused, mut letters) = (0, 0);
    for i in 0..150 {
        x.activate(window.id).unwrap();
        let typed = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_micros(20_000 + i * 137));
                let take = other.set_input_focus(InputFocus::PARENT, own, x11rb::CURRENT_TIME);
                take.unwrap().check().unwrap();
            });
            post(&mut input, &format!("type \"{}\"", "x".repeat(20)), Some(target))
        });
        match typed {
            Ok(()) => {}
            Err(e) if e.starts_with(drive::OFF_TARGET) => refused += 1,
            Err(e) => panic!("{e}"),
        }
        other.get_input_focus().unwrap().reply().unwrap();
        while let Some(event) = other.poll_for_event().unwrap() {
            letters += u32::from(matches!(event, Event::KeyPress(_)));
        }
    }
    assert!(refused > 100, "the other window took the keyboard in time: {refused}");
    assert_eq!(letters, 0, "letters in the other window");
    // It has the front again: the text goes on, in the full screen too.
    x.activate(window.id).unwrap();
    assert_eq!(post(&mut input, "press a", Some(target)), Ok(()));
    other
        .set_input_focus(InputFocus::PARENT, own, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(post(&mut input, "press a", Some(target)), Err(drive::OFF_TARGET.into()));
    assert_eq!(
        post(&mut input, "press a", None),
        Ok(()),
        "without --private any window will do"
    );
}

const LENDS: &str = "FREEFALL_E2E_LENDS";

/// The other side of the next test: a Freefall that types `$FREEFALL_E2E_LENDS`
/// and then waits to be killed.
#[test]
fn a_client_that_is_killed() {
    let Ok(text) = std::env::var(LENDS) else { return };
    let (monitor, _user) = ChannelMonitor::new();
    let mut input = XTestInput::new(X11::connect().unwrap(), monitor.input_count(), Posted::default()).unwrap();
    go(&mut input, &format!("type {}", serde_json::to_string(&text).unwrap()));
    println!("\nTYPED");
    std::thread::sleep(Duration::from_secs(60));
}

/// Type `text` in a client of its own and kill it as the kernel does.
fn killed_after(text: &str) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_client_that_is_killed", "--nocapture"])
        .env(LENDS, text)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let typed = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .any(|line| line.unwrap() == "TYPED");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(typed);
}

#[test]
fn keys_a_killed_client_borrowed_are_taken_back() {
    if std::env::var("FREEFALL_LINUX_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: run clients/linux/scripts/e2e.sh (sets FREEFALL_LINUX_E2E=1)");
        return;
    }
    let x = X11::connect().unwrap();
    let (conn, _) = x11rb::connect(None).unwrap();
    let spare = || x.key_map().unwrap().spare();
    let chars = |from: u32, n: u32| -> String { (from..from + n).map(|c| char::from_u32(c).unwrap()).collect() };
    let new = || {
        let (monitor, user) = ChannelMonitor::new();
        let input = XTestInput::new(X11::connect().unwrap(), monitor.input_count(), Posted::default()).unwrap();
        (input, user)
    };
    let types = |input: &mut XTestInput, text: &str| go(input, &format!("type \"{text}\""));
    let syms = |code: u8| {
        let map = x.key_map().unwrap();
        let per = usize::from(map.per_keycode);
        let at = usize::from(code - map.min_keycode) * per;
        map.syms[at..at + per].to_vec()
    };
    let assign = |code: u8, syms: &[u32]| {
        conn.change_keyboard_mapping(1, code, syms.len() as u8, syms)
            .unwrap()
            .check()
            .unwrap();
    };
    // Two keys the user made with xmodmap: a character of their own, and one
    // that Freefall borrows as well.
    let before = spare();
    let (own, same) = (before[0], before[1]);
    assign(own, &[0x0100_4e2d]);
    assign(same, &[0xe9]);
    let (own_syms, same_syms) = (syms(own), syms(same));
    let start = spare();
    let few = start.len() as u32 / 2;

    // Killed again and again: without help the third finds no free keycode.
    for i in 0..4 {
        killed_after(&chars(0x5000 + i * 100, start.len() as u32));
        assert!(spare().len() < 3, "a killed client gives nothing back: {:?}", spare());
    }
    eprintln!("{} spare keys, left behind: {:x?}", start.len(), syms(start[0]));
    let (mut input, _user) = new();
    types(&mut input, &chars(0x6000, 2 * start.len() as u32));
    drop(input);
    assert_eq!(spare(), start, "all taken back");
    // One that types nothing takes them back as well.
    killed_after(&chars(0x5000, few));
    assert_eq!(spare().len(), start.len() - few as usize);
    drop(new());
    assert_eq!(spare(), start);

    // The keys of a Freefall that still runs stay its own.
    let (mut first, _user) = new();
    types(&mut first, &chars(0x5000, few));
    let (mut second, _user) = new();
    types(&mut second, &chars(0x6000, few));
    assert_eq!(spare().len(), start.len() - 2 * few as usize);
    drop(second);
    assert_eq!(spare().len(), start.len() - few as usize);
    types(&mut first, &chars(0x5000, few));
    drop(first);
    assert_eq!(spare(), start);

    // Since the kill the user gave one of the keys a character of their own.
    killed_after(&chars(0x5000, few));
    let left = *start.iter().find(|c| !spare().contains(c)).unwrap();
    assign(left, &[0x0100_5b57]);
    drop(new());
    assert_eq!(syms(left)[0], 0x0100_5b57);
    assert_eq!(spare().len(), start.len() - 1);
    assign(left, &[0]);
    // A new layout writes the whole map: what is on it is the user's.
    killed_after(&chars(0x5000, few));
    setxkbmap(&["-layout", "de"]);
    let german = x.key_map().unwrap().syms;
    drop(new());
    assert!(x.key_map().unwrap().syms == german);
    setxkbmap(&["-layout", "us"]);
    assign(own, &[0x0100_4e2d]);
    assign(same, &[0xe9]);

    // A list that is no list.
    let list = conn
        .intern_atom(false, b"_FREEFALL_LENT_KEYS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let root = conn.setup().roots[0].root;
    let junk = [&[9999, 1, 2, 0, 0, 0, 38, 0x62, 0x42, u32::from(own), 0, 0][..], &[7]].concat();
    conn.change_property32(PropMode::REPLACE, root, list, AtomEnum::CARDINAL, &junk)
        .unwrap()
        .check()
        .unwrap();
    let whole = x.key_map().unwrap().syms;
    drop(new());
    assert!(x.key_map().unwrap().syms == whole);
    assert_eq!((syms(own), syms(same)), (own_syms, same_syms), "the user's own keys");
    let mut took: Vec<Duration> = (0..21)
        .map(|_| {
            let x = X11::connect().unwrap();
            let (monitor, _user) = ChannelMonitor::new();
            let start = Instant::now();
            let _input = XTestInput::new(x, monitor.input_count(), Posted::default()).unwrap();
            start.elapsed()
        })
        .collect();
    took.sort();
    eprintln!("a start takes {:?}, at most {:?}", took[10], took[20]);
    assign(own, &[0]);
    assign(same, &[0]);
    assert_eq!(spare(), before);
}
