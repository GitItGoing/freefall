//! The real Linux backends against Xvfb, at-spi2-core and two GTK fixture
//! windows (one the target, one another app stacked over it). Run by
//! `clients/linux/scripts/e2e.sh`, which starts all of that on a Linux
//! machine (CI: ubuntu-latest). Skipped unless FREEFALL_LINUX_E2E=1, and
//! compiled only on Linux.
//!
//! Everything happens on the virtual X server: nothing on a real screen is
//! captured, and XTest only types into Xvfb.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Capture, Input};
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{CaptureScope, ProcessProbe, TargetBinding, element_table, plan_capture};
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::safety::{EVENT_TAG, UserEventKind};
use freefall_linux::atspi_dbus::DbusSource;
use freefall_linux::ax::AtspiAx;
use freefall_linux::monitor::{ChannelMonitor, InputCount, Posted};
use freefall_linux::pixels::Canvas;
use freefall_linux::proc::ProcProbe;
use freefall_linux::x11::{X11, X11Capture, XTestInput, start_monitor};
use serde_json::Value;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

fn enabled() -> bool {
    if std::env::var("FREEFALL_LINUX_E2E").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipped: run clients/linux/scripts/e2e.sh (sets FREEFALL_LINUX_E2E=1)");
    false
}

fn status(var: &str) -> Value {
    let path = std::env::var(var).unwrap_or_else(|_| panic!("{var} not set"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn binding(var: &str) -> TargetBinding {
    let pid = status(var)["pid"].as_u64().unwrap() as u32;
    TargetBinding {
        pid,
        start_time: ProcProbe.start_time(pid).expect("fixture is running"),
    }
}

/// Stops a process, and lets it go on when dropped (a failed test too).
struct Frozen(u32);
impl Frozen {
    fn new(pid: u32) -> Frozen {
        signal(pid, "-STOP");
        Frozen(pid)
    }
}
impl Drop for Frozen {
    fn drop(&mut self) {
        signal(self.0, "-CONT");
    }
}

fn signal(pid: u32, name: &str) {
    let sent = Command::new("kill").args([name, &pid.to_string()]).status();
    assert!(sent.is_ok_and(|s| s.success()), "kill {name} {pid}");
}

/// The Private frame, or None while no window of the target may be shown.
fn private_canvas(c: &mut X11Capture, target: TargetBinding) -> Option<Canvas> {
    let windows = c.windows();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    windows.iter().find(|w| w.owner == target && w.on_screen)?;
    let plan = plan_capture(&scope, c.display_bounds(1).unwrap(), &windows).ok()?;
    c.grab_canvas(1, &plan).ok().map(|(canvas, _)| canvas)
}

fn a_frozen_app_never_shows(target: TargetBinding) {
    let never = |c: &mut X11Capture, when: &str| {
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            if let Some(canvas) = private_canvas(c, target) {
                let red = canvas.rgb.chunks(3).filter(|p| is_red(p)).count();
                panic!("{when}: a frame of an app that drew nothing, {red} pixels of the other app in it");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let shows = |c: &mut X11Capture, when: &str| {
        let mut shown = None;
        wait_for(when, || {
            shown = private_canvas(c, target);
            shown.is_some()
        });
        let red = shown.unwrap().rgb.chunks(3).filter(|p| is_red(p)).count();
        assert_eq!(red, 0, "{when}: pixels of the other app");
    };

    let win = X11::connect()
        .unwrap()
        .list()
        .into_iter()
        .find(|w| w.pid == Some(target.pid) && w.viewable)
        .unwrap();
    let (conn, _) = RustConnection::connect(None).unwrap();
    let resize = |w: i32, h: i32| {
        let size = ConfigureWindowAux::new().width(w as u32).height(h as u32);
        conn.configure_window(win.id, &size).unwrap().check().unwrap();
        conn.flush().unwrap();
    };

    let mut c;
    {
        let _frozen = Frozen::new(target.pid);
        c = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
        never(&mut c, "just redirected");
    }
    shows(&mut c, "after the app went on");
    {
        let _frozen = Frozen::new(target.pid);
        resize(win.rect[2] + 40, win.rect[3] + 40);
        let now = X11::connect()
            .unwrap()
            .list()
            .into_iter()
            .find(|w| w.id == win.id)
            .unwrap();
        assert_eq!(now.rect[2], win.rect[2] + 40, "the window has its new size");
        never(&mut c, "just resized");
    }
    shows(&mut c, "after the resized app went on");
    resize(win.rect[2], win.rect[3]);
    shows(&mut c, "back at its size");

    // A window that moves, and one that another window uncovers: the server
    // reports both as changed although nobody drew.
    let cover = conn.generate_id().unwrap();
    let (root, [l, t, w, h]) = (conn.setup().roots[0].root, win.rect);
    let look = CreateWindowAux::new().background_pixel(0xff0000).override_redirect(1);
    let class = WindowClass::INPUT_OUTPUT;
    conn.create_window(
        0,
        cover,
        root,
        l as i16,
        t as i16,
        w as u16 + 60,
        h as u16 + 60,
        0,
        class,
        0,
        &look,
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(cover).unwrap().check().unwrap();
    drop(c); // its pixmap goes, so the next capture gets a new one
    {
        let _frozen = Frozen::new(target.pid);
        c = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
        never(&mut c, "covered by the other app");
        let to = |x: i32, y: i32| {
            conn.configure_window(win.frame, &ConfigureWindowAux::new().x(x).y(y))
                .unwrap()
                .check()
                .unwrap();
        };
        to(l + 30, t + 30);
        never(&mut c, "just moved");
        to(l, t);
        never(&mut c, "moved back");
        conn.unmap_window(cover).unwrap().check().unwrap();
        never(&mut c, "just uncovered");
    }
    shows(&mut c, "after the uncovered app went on");
    conn.destroy_window(cover).unwrap().check().unwrap();
}

fn is_red(p: &[u8]) -> bool {
    p[0] > 150 && p[1] < 100 && p[2] < 100
}

#[test]
fn xvfb_end_to_end() {
    if !enabled() {
        return;
    }
    let target = binding("FREEFALL_FIXTURE_STATUS");
    let other = binding("FREEFALL_OTHER_STATUS");

    // 1. Window list: both fixtures, owned by pid plus start time.
    let x = X11::connect().unwrap();
    let pointer_before = x.pointer().unwrap();
    let mut full = X11Capture::new(X11::connect().unwrap(), None).unwrap();
    let windows = full.windows();
    assert!(
        windows.iter().any(|w| w.owner == target && w.on_screen),
        "target window listed: {windows:?}"
    );
    assert!(
        windows.iter().any(|w| w.owner == other && w.on_screen),
        "other window listed"
    );
    let displays = full.displays();
    assert_eq!(displays.len(), 1);
    let bounds = full.display_bounds(1).unwrap();
    assert_eq!(bounds, [0.0, 0.0, 1280.0, 800.0]);

    // 2. Full screen (the default): the whole display, other apps included.
    let plan = plan_capture(&CaptureScope::FullScreen { display: 1 }, bounds, &windows).unwrap();
    let (canvas, owner) = full.grab_canvas(1, &plan).unwrap();
    assert_eq!((canvas.width, canvas.height, owner), (1280, 800, None));
    assert!(
        canvas.rgb.chunks(3).any(is_red),
        "the other app shows in a full-screen frame"
    );
    let frame = full.grab(1, &plan).unwrap();
    assert_eq!(&frame.jpeg[..2], &[0xff, 0xd8]);

    // An app that cannot draw (stopped) never shows: the server fills a newly
    // redirected or resized window with a copy of the screen, the other app
    // on top included, and reports the whole window as changed on its own.
    a_frozen_app_never_shows(target);

    // 3. Private mode: only the target's own pixels, even where the other
    //    window covers it; black everywhere else.
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let mut private = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
    // The target's window counts only once Damage reports the app redrew it
    // after the redirect; until then there is no Private frame at all.
    let mut seen_unpainted = false;
    wait_for("the target's first paint", || {
        let on = private.windows().iter().any(|w| w.owner == target && w.on_screen);
        seen_unpainted |= !on;
        on
    });
    eprintln!("private: target unpainted on the first listing: {seen_unpainted}");
    let plan = plan_capture(&scope, bounds, &private.windows()).unwrap();
    assert_eq!(plan.windows, Some(1));
    let (canvas, owner) = private.grab_canvas(1, &plan).unwrap();
    assert_eq!(owner, Some(target));
    assert!(
        !canvas.rgb.chunks(3).any(is_red),
        "no pixel of the other app in a Private frame"
    );
    assert_eq!(&canvas.rgb[..3], &[0, 0, 0], "the padding around the window is black");
    assert!(
        canvas.rgb.chunks(3).filter(|p| p[2] > 150 && p[0] < 100).count() > 1000,
        "the target's blue shows"
    );

    // 4. Accessibility: the target only; the password field is listed by
    // role and frame only, never its name or text.
    let mut ax = AtspiAx::new(DbusSource::connect().unwrap(), Box::new(ProcProbe));
    let size = [canvas.width, canvas.height];
    let tree = ax.tree(target, plan.region, size).unwrap();
    let (table, _) = element_table(&tree, target, size);
    let titles: Vec<String> = table.iter().filter_map(|e| e.title.clone()).collect();
    assert!(
        titles.contains(&"Press me".into()) && titles.contains(&"Name".into()),
        "{titles:?}"
    );
    assert!(
        !titles.contains(&"Password".into()),
        "password field listed: {titles:?}"
    );
    let pw: Vec<_> = table.iter().filter(|e| e.role == "password").collect();
    assert_eq!(pw.len(), 1, "the password field is listed by role: {table:?}");
    assert!(pw[0].title.is_none() && pw[0].value.is_none());
    let dump = serde_json::to_string(&table).unwrap();
    assert!(!dump.contains("hunter2"), "the password text leaked");

    // 5. Background mode acts through AT-SPI without the pointer.
    let el = |t: &str| table.iter().find(|e| e.title.as_deref() == Some(t)).unwrap().clone();
    assert_eq!(ax.act(target, &el("Press me"), &AxAction::Press), Ok("ax-press"));
    wait_for("the press", || status("FREEFALL_FIXTURE_STATUS")["pressed"] == 1);
    assert_eq!(ax.act(target, &el("Name"), &AxAction::Focus), Ok("ax-focus"));
    // GTK can acknowledge InsertText after inserting only a UTF-8 prefix.
    // Read back the entire field, including a further insert after the emoji.
    let mut name = String::new();
    for text in ["Ada", " 李明🙂", " é!"] {
        assert_eq!(
            ax.act(target, &el("Name"), &AxAction::Insert(text.into())),
            Ok("ax-insert")
        );
        name.push_str(text);
        wait_for(&format!("Name to contain exactly {name:?}"), || {
            status("FREEFALL_FIXTURE_STATUS")["name"] == name.as_str()
        });
    }
    assert_eq!(status("FREEFALL_OTHER_STATUS")["name"], "");
    assert_eq!(
        status("FREEFALL_OTHER_STATUS")["pressed"],
        0,
        "the other app was not touched"
    );
    assert_eq!(x.pointer().unwrap(), pointer_before, "the pointer did not move");

    // 6. Esc twice monitor: XInput2 raw events arrive, and XTest (agent)
    //    input is tagged so it never counts as the user's.
    let (mut monitor, tx) = ChannelMonitor::new();
    let posted = Posted::default();
    start_monitor(tx, posted.clone()).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mut xtest = XTestInput::new(X11::connect().unwrap(), InputCount::default(), posted).unwrap();
    let esc = [
        PlannedEvent::KeyDown { key: "escape".into() },
        PlannedEvent::KeyUp { key: "escape".into() },
    ];
    xtest.post(&esc, Mode::Drive, None).unwrap();
    let mut seen = Vec::new();
    wait_for("the raw Escape", || {
        seen.extend(monitor.drain());
        seen.iter().any(|u| u.kind == UserEventKind::KeyDown { escape: true })
    });
    assert!(
        seen.iter().all(|u| u.tag == EVENT_TAG),
        "XTest input is tagged as the agent's: {seen:?}"
    );
    // The same key from another program that uses XTest, as x11vnc does for
    // the user who sits at the other end.
    let (remote, _) = RustConnection::connect(None).unwrap();
    let escape = x.key_map().unwrap().codes(0xff1b)[0];
    for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
        remote.xtest_fake_input(kind, escape, 0, x11rb::NONE, 0, 0, 0).unwrap();
    }
    remote.flush().unwrap();
    wait_for("the user's Escape over XTest", || {
        monitor
            .drain()
            .iter()
            .any(|u| u.kind == UserEventKind::KeyDown { escape: true } && u.tag == 0)
    });

    // 7. The whole client against the real brain (fake model), Private mode.
    if let Ok(python) = std::env::var("FREEFALL_PYTHON") {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let fixture = PathBuf::from(std::env::var_os("FREEFALL_FIXTURE_STATUS").unwrap());
        let data = fixture.parent().unwrap().join("brain");
        std::fs::create_dir_all(&data).unwrap();
        let mut brain = Command::new(python)
            .arg(root.join("clients/scripts/fake_brain.py"))
            .arg("--data-dir")
            .arg(&data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(brain.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().strip_prefix("PORT ").unwrap().to_string();
        let real = freefall_linux::real_backends(Mode::DryRun, Some("freefall-fixture")).unwrap_or_else(|err| {
            let x11 = X11::connect().unwrap().candidates(&ProcProbe);
            let atspi = DbusSource::connect().map(|mut d| d.app_names()).unwrap_or_default();
            panic!("{err}\nX11 candidates: {x11:?}\nAT-SPI apps: {atspi:?}")
        });
        assert_eq!(real.target, Some(target), "--private resolved to the fixture");
        let args = Args {
            brain: format!("ws://127.0.0.1:{port}/v1/session"),
            text: Some("show me a dry run".into()),
            mode: Mode::DryRun,
            private: Some("freefall-fixture".into()),
            fake: false,
            seconds: 20,
            yes: false,
            show_password_managers: false,
        };
        assert!(real.monitor.is_some(), "the XInput2 monitor started");
        let monitor = freefall_linux::require_monitor(Mode::DryRun, real.monitor).unwrap();
        let hooks = RunHooks {
            target: real.target.unwrap_or(FAKE_TARGET),
            user_events: freefall_linux::user_monitor(monitor),
            // Xvfb: a virtual screen, nothing of this computer.
            consent: None,
            owner_token: None,
            confirmer: None,
            drive: None,
        };
        let out = runner::run_with(freefall_linux::CLIENT_NAME, &args, real.backends, hooks).unwrap();
        drop(brain.stdin.take());
        let _ = brain.wait();
        assert!(out[0].starts_with("session "), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("timed out")), "{out:?}");
    }
}
