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
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Capture, Input};
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{
    CapturePlan, CaptureScope, ProcessProbe, TargetBinding, element_table, plan_capture,
};
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::safety::{EVENT_TAG, UserEventKind};
use freefall_linux::atspi_dbus::DbusSource;
use freefall_linux::ax::AtspiAx;
use freefall_linux::drawn::Drawn;
use freefall_linux::monitor::{ChannelMonitor, InputCount, Posted};
use freefall_linux::pixels::{Canvas, PixelFormat, to_rgb};
use freefall_linux::proc::ProcProbe;
use freefall_linux::x11::{X11, X11Capture, XTestInput, start_monitor};
use serde_json::Value;
use x11rb::connection::Connection as _;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, PropMode, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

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

/// Windows of this test's own, on a server without a window manager.
struct Desk {
    conn: RustConnection,
    root: Window,
}

impl Desk {
    fn new() -> Desk {
        let (conn, screen) = RustConnection::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        Desk { conn, root }
    }
    fn atom(&self, name: &str) -> u32 {
        let atom = self.conn.intern_atom(false, name.as_bytes()).unwrap();
        atom.reply().unwrap().atom
    }
    /// A mapped window of this process, called `class`.
    fn open(&self, parent: Window, [x, y, w, h]: [i32; 4], popup: bool, class: &str) -> Window {
        let id = self.conn.generate_id().unwrap();
        let look = CreateWindowAux::new()
            .background_pixel(0x00ff00)
            .override_redirect(u32::from(popup));
        let (x, y, w, h) = (x as i16, y as i16, w as u16, h as u16);
        let kind = WindowClass::INPUT_OUTPUT;
        let made = self.conn.create_window(0, id, parent, x, y, w, h, 0, kind, 0, &look);
        made.unwrap().check().unwrap();
        if !class.is_empty() {
            let (pid, name) = (self.atom("_NET_WM_PID"), format!("{class}\0{class}\0"));
            let put = PropMode::REPLACE;
            let set = self
                .conn
                .change_property32(put, id, pid, AtomEnum::CARDINAL, &[std::process::id()]);
            set.unwrap().check().unwrap();
            let set = self
                .conn
                .change_property8(put, id, AtomEnum::WM_CLASS, AtomEnum::STRING, name.as_bytes());
            set.unwrap().check().unwrap();
        }
        self.conn.map_window(id).unwrap().check().unwrap();
        id
    }
    fn close(&self, id: Window) {
        self.conn.destroy_window(id).unwrap().check().unwrap();
    }
    /// A monitor over the full height, from `x` on and `width` wide.
    fn monitor(&self, [x, width]: [u16; 2], primary: bool) -> u32 {
        let name = self.atom(&format!("freefall-test-{x}"));
        let monitor = MonitorInfo {
            name,
            primary,
            automatic: false,
            x: x as i16,
            y: 0,
            width,
            height: 800,
            width_in_millimeters: 0,
            height_in_millimeters: 0,
            outputs: vec![],
        };
        let set = self.conn.randr_set_monitor(self.root, monitor);
        set.unwrap().check().unwrap();
        name
    }

    fn no_monitor(&self, name: u32) {
        let gone = self.conn.randr_delete_monitor(self.root, name);
        gone.unwrap().check().unwrap();
    }

    /// What a window manager says it manages.
    fn manage(&self, ids: &[Window]) {
        let list = self.atom("_NET_CLIENT_LIST_STACKING");
        let set = self
            .conn
            .change_property32(PropMode::REPLACE, self.root, list, AtomEnum::WINDOW, ids);
        set.unwrap().check().unwrap();
    }
    /// A minimized window of the app `pid`, below all others.
    fn minimized(&self, at: [i32; 4], pid: u32) -> Window {
        let id = self.open(self.root, at, false, "freefall-fixture");
        let put = |name: &str, kind: AtomEnum, value: u32| {
            let set = self
                .conn
                .change_property32(PropMode::REPLACE, id, self.atom(name), kind, &[value]);
            set.unwrap().check().unwrap();
        };
        put("_NET_WM_PID", AtomEnum::CARDINAL, pid);
        put("_NET_WM_STATE", AtomEnum::ATOM, self.atom("_NET_WM_STATE_HIDDEN"));
        let below = ConfigureWindowAux::new().stack_mode(StackMode::BELOW);
        self.conn.configure_window(id, &below).unwrap().check().unwrap();
        id
    }
}

fn windows_that_come_and_go_are_listed_right(target: TargetBinding) {
    let (desk, x) = (Desk::new(), X11::connect().unwrap());
    let vaults = || x.password_manager_windows();
    assert_eq!(vaults(), Vec::<[f64; 4]>::new());
    // One that opens between two looks is in the second one, and one that a
    // window opens over is hidden where it still shows.
    let vault = desk.open(desk.root, [600, 500, 200, 100], false, "keepassxc");
    assert_eq!(vaults(), [[600.0, 500.0, 200.0, 100.0]]);
    let over = desk.open(desk.root, [600, 500, 200, 40], false, "editor");
    assert_eq!(vaults(), [[600.0, 540.0, 200.0, 60.0]]);
    desk.close(over);
    desk.close(vault);
    assert_eq!(vaults(), Vec::<[f64; 4]>::new());

    // With a window manager: the app's window sits two levels deep in its
    // frame, a menu is on the root, and the list still names a window that
    // is gone.
    let frame = desk.open(desk.root, [500, 400, 220, 140], false, "");
    let inner = desk.open(frame, [4, 20, 210, 110], false, "");
    let client = desk.open(inner, [1, 2, 200, 100], false, "bitwarden");
    let menu = desk.open(desk.root, [900, 600, 50, 60], true, "bitwarden");
    let unmanaged = desk.open(desk.root, [20, 700, 50, 60], false, "bitwarden");
    let gone = desk.open(desk.root, [0, 0, 9, 9], false, "bitwarden");
    desk.manage(&[gone, client]);
    desk.close(gone);
    let mine: Vec<_> = x
        .list()
        .into_iter()
        .filter(|w| w.pid == Some(std::process::id()))
        .map(|w| (w.id, w.frame, w.rect, w.offset, w.viewable))
        .collect();
    assert_eq!(
        mine,
        [
            (client, frame, [505, 422, 200, 100], [5, 22], true),
            (menu, menu, [900, 600, 50, 60], [0, 0], true),
        ]
    );
    assert_eq!(
        vaults(),
        [[900.0, 600.0, 50.0, 60.0], [505.0, 422.0, 200.0, 100.0]],
        "front to back"
    );
    for w in [frame, menu, unmanaged] {
        desk.close(w);
    }
    let list = desk.atom("_NET_CLIENT_LIST_STACKING");
    desk.conn.delete_property(desk.root, list).unwrap().check().unwrap();

    // Windows that close while they are asked about spoil nothing.
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let busy = Desk::new();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let ids = [0; 5].map(|_| busy.open(busy.root, [0, 700, 30, 30], false, "busy"));
                ids.iter().for_each(|id| busy.close(*id));
            }
        });
        let vault = desk.open(desk.root, [600, 500, 200, 100], false, "keepassxc");
        let looks: Vec<bool> = (0..300)
            .map(|_| {
                let there = x.list().iter().any(|w| w.pid == Some(target.pid) && w.viewable);
                there && vaults() == [[600.0, 500.0, 200.0, 100.0]]
            })
            .collect();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        desk.close(vault);
        assert!(looks.iter().all(|ok| *ok), "{looks:?}");
    });
}

/// The server reached as through `ssh -X`: every byte arrives, no file handle does.
fn a_connection_without_file_handles_still_gives_pictures(plan: &CapturePlan) {
    let number = std::env::var("DISPLAY").unwrap();
    let server = format!("/tmp/.X11-unix/X{}", number.trim_start_matches(':'));
    let door = TcpListener::bind("127.0.0.1:0").unwrap();
    let display = door.local_addr().unwrap().port() - 6000; // where X looks for display N
    std::thread::spawn(move || {
        let (mut client, _) = door.accept().unwrap();
        let mut server = UnixStream::connect(server).unwrap();
        let (mut asked, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
        std::thread::spawn(move || std::io::copy(&mut asked, &mut to)); // both end with the test
        std::io::copy(&mut server, &mut client)
    });
    let far = X11::connect_to(Some(&format!("127.0.0.1:{display}"))).unwrap();
    let mut far = X11Capture::new(far, None).unwrap();
    let mut near = X11Capture::new(X11::connect().unwrap(), None).unwrap();
    wait_for("the same picture through both", || {
        far.grab_canvas(1, plan).unwrap().0.rgb == near.grab_canvas(1, plan).unwrap().0.rgb
    });
    assert_eq!((near.shares_memory(), far.shares_memory()), (true, false));
}

/// `Capture::drawn` looks at the screen, but a Private frame is read from the
/// target's own pixmaps: what it draws behind another window counts too.
fn drawing_behind_another_window_is_noticed(target: TargetBinding) {
    let mut c = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
    wait_for("a private frame", || private_canvas(&mut c, target).is_some());
    let app = X11::connect().unwrap().list();
    let app = app.iter().find(|w| w.pid == Some(target.pid) && w.viewable).unwrap();
    let desk = Desk::new();
    let [l, t, w, h] = app.rect;
    let cover = desk.open(desk.root, [l - 5, t - 5, w + 10, h + 10], true, "");
    // A compositor that does not paint what nobody sees: nothing is drawn on
    // the screen for a window that is covered.
    let manual = Redirect::MANUAL;
    desk.conn.composite_query_version(0, 4).unwrap().reply().unwrap();
    let redirected = desk.conn.composite_redirect_subwindows(desk.root, manual).unwrap();
    redirected.check().unwrap();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let look = |c: &mut X11Capture| {
        let plan = plan_capture(&scope, c.display_bounds(1).unwrap(), &c.windows()).unwrap();
        c.grab_pixels(1, &plan).unwrap().unwrap().0
    };
    assert_eq!(c.drawn(Duration::ZERO), Some(true), "not known yet: look");
    wait_for("a still screen", || {
        look(&mut c);
        c.drawn(Duration::from_millis(40)) == Some(false)
    });
    let before = look(&mut c);
    let blue = desk.conn.generate_id().unwrap();
    let paint = CreateGCAux::new().foreground(0x0000ff);
    desk.conn.create_gc(blue, app.id, &paint).unwrap().check().unwrap();
    let spot = Rectangle {
        x: 5,
        y: 5,
        width: 40,
        height: 40,
    };
    let filled = desk.conn.poly_fill_rectangle(app.id, blue, &[spot]).unwrap();
    filled.check().unwrap();
    let said = c.drawn(Duration::from_millis(200));
    assert!(before != look(&mut c), "the frame shows it");
    assert_ne!(said, Some(false), "and it was said");
    let undone = desk.conn.composite_unredirect_subwindows(desk.root, manual).unwrap();
    undone.check().unwrap();
    desk.close(cover);
}

/// Its own display, closed at the end.
fn another_display(more: &[&str]) -> (Child, String) {
    let mut xvfb = Command::new("Xvfb")
        .args(["-displayfd", "1", "-screen", "0", "640x480x24", "-nolisten", "tcp"])
        .args(more)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut number = String::new();
    let mut out = BufReader::new(xvfb.stdout.take().unwrap());
    out.read_line(&mut number).unwrap();
    (xvfb, format!(":{}", number.trim()))
}

/// `Capture::drawn`: at once when something is drawn, and not without that.
fn drawing_is_noticed_at_once(full: &mut X11Capture, plan: &CapturePlan) {
    let desk = Desk::new();
    let window = desk.open(desk.root, [700, 600, 90, 60], true, "");
    let draw = |desk: &Desk| {
        let cleared = desk.conn.clear_area(false, window, 0, 0, 5, 5).unwrap();
        cleared.check().unwrap();
    };
    assert_eq!(full.drawn(Duration::ZERO), Some(true), "not known yet: look");
    // The fixtures have a text cursor that may blink.
    wait_for("a still screen", || {
        full.grab_pixels(1, plan).unwrap();
        full.drawn(Duration::from_millis(40)) == Some(false)
    });
    full.grab_pixels(1, plan).unwrap();
    std::thread::scope(|s| {
        let start = Instant::now();
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(30));
            draw(&desk);
        });
        assert_eq!(full.drawn(Duration::from_secs(5)), Some(true));
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    });
    // It stays true until the next picture, however often it is asked.
    draw(&desk);
    assert_eq!(full.drawn(Duration::ZERO), Some(true));
    assert_eq!(full.drawn(Duration::ZERO), Some(true));
    wait_for("nothing drawn since the picture", || {
        full.grab_pixels(1, plan).unwrap();
        full.drawn(Duration::from_millis(5)) == Some(false)
    });
    // And when it was: the first of them, however many follow.
    let watch = Drawn::watch(None).unwrap();
    wait_for("a screen that stands still", || {
        watch.reset();
        watch.wait(Duration::from_millis(40)) == Some(false)
    });
    assert_eq!(watch.first(), None);
    let before = Instant::now();
    draw(&desk);
    assert_eq!(watch.wait(Duration::from_secs(5)), Some(true));
    let (first, after) = (watch.first().unwrap(), Instant::now());
    assert!(before <= first && first <= after);
    std::thread::sleep(Duration::from_millis(20));
    draw(&desk);
    desk.conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(watch.first(), Some(first));
    desk.close(window);

    // A server without Damage: not offered. One that goes away: not any more.
    let (mut plain, name) = another_display(&["-extension", "DAMAGE"]);
    assert!(Drawn::watch(Some(&name)).is_none());
    let (mut leaving, name) = another_display(&[]);
    let watch = Drawn::watch(Some(&name)).unwrap();
    watch.reset();
    assert_eq!(watch.wait(Duration::ZERO), Some(false));
    for xvfb in [&mut plain, &mut leaving] {
        xvfb.kill().unwrap();
        xvfb.wait().unwrap();
    }
    assert_eq!(watch.wait(Duration::from_secs(5)), None);
    watch.reset();
    assert_eq!(watch.wait(Duration::ZERO), None);
}

/// Two monitors side by side: the picture of one is its own half.
fn each_monitor_has_its_own_pixels(full: &mut X11Capture, bounds: [f64; 4]) {
    let desk = Desk::new();
    let names = [0, 640].map(|x| desk.monitor([x, 640], false));
    let ids: Vec<u32> = full.displays().iter().map(|d| d.id).collect();
    let grab = |full: &mut X11Capture, area: [f64; 4]| {
        let id = ids.iter().find(|id| full.display_bounds(**id) == Some(area));
        let id = *id.unwrap_or_else(|| panic!("no monitor at {area:?}"));
        let plan = plan_capture(&CaptureScope::FullScreen { display: id }, area, &[]).unwrap();
        full.grab_pixels(id, &plan).unwrap().unwrap().0
    };
    wait_for("both halves of one picture", || {
        let left = grab(full, [0.0, 0.0, 640.0, 800.0]);
        let right = grab(full, [640.0, 0.0, 640.0, 800.0]);
        let mut both = Vec::new();
        for (l, r) in left.rgb.chunks(640 * 3).zip(right.rgb.chunks(640 * 3)) {
            both.extend([l, r].concat());
        }
        left != right && both == grab(full, bounds).rgb
    });
    for name in names {
        desk.no_monitor(name);
    }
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
    // The shared memory holds what the server sends over the connection, for
    // a small picture, then for one that needs more memory, and small again.
    let desk = Desk::new();
    for [x, y, w, h] in [[90, 90, 33, 7], [0, 0, 1280, 800], [300, 200, 401, 300]] {
        let mut part = plan.clone();
        part.region = [x, y, w, h].map(f64::from);
        let seen = |full: &mut X11Capture| {
            let kind = ImageFormat::Z_PIXMAP;
            let sent = desk
                .conn
                .get_image(kind, desk.root, x as i16, y as i16, w as u16, h as u16, !0);
            let raw = sent.unwrap().reply().unwrap().data;
            let rgb = to_rgb(&raw, w as u32, h as u32, w as usize * 4, PixelFormat::BGRX).unwrap();
            full.grab_canvas(1, &part).unwrap().0.rgb == rgb
        };
        wait_for("the same picture both ways", || seen(&mut full));
        assert!(full.shares_memory(), "Xvfb offers it, so it is used");
    }
    let mut outside = plan.clone();
    outside.region = [1200.0, 0.0, 200.0, 100.0];
    assert!(full.grab_canvas(1, &outside).is_err(), "past the edge of the screen");
    assert!(!full.shares_memory(), "and no earlier picture stays behind");
    let frame = full.grab(1, &plan).unwrap();
    assert_eq!(&frame.jpeg[..2], &[0xff, 0xd8]);
    // As pixels: the same picture, black where a password manager is.
    let mut hiding = plan.clone();
    hiding.hide = vec![[100.0, 90.0, 300.0, 200.0]];
    wait_for("the same picture as pixels", || {
        let mut canvas = full.grab_canvas(1, &plan).unwrap().0;
        let (p, owner) = full.grab_pixels(1, &hiding).unwrap().unwrap();
        assert_eq!((p.width, p.height, owner), (1280, 800, None));
        for y in 90..290 {
            let row = (y * 1280 + 100) * 3..(y * 1280 + 400) * 3;
            assert!(p.rgb[row.clone()].iter().all(|v| *v == 0), "row {y} is hidden");
            canvas.rgb[row].fill(0);
        }
        p.rgb == canvas.rgb
    });
    a_connection_without_file_handles_still_gives_pictures(&plan);
    drawing_is_noticed_at_once(&mut full, &plan);
    drawing_behind_another_window_is_noticed(target);
    each_monitor_has_its_own_pixels(&mut full, bounds);

    windows_that_come_and_go_are_listed_right(target);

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

    // The same tree read next to the session, and an app that hangs: said
    // after one timeout, and fine again once the app goes on.
    let started = |ax: &mut AtspiAx<DbusSource>| {
        assert!(ax.start(target, plan.region, size));
        let mut read = None;
        wait_for("the read", || {
            read = ax.finished();
            read.is_some()
        });
        read.unwrap()
    };
    assert_eq!(started(&mut ax), Ok(tree.clone()));
    {
        let _frozen = Frozen::new(target.pid);
        let asked = Instant::now();
        assert_eq!(started(&mut ax), Err("at-spi: the app does not answer".into()));
        assert!(asked.elapsed() < Duration::from_secs(3), "{:?}", asked.elapsed());
    }
    assert_eq!(ax.tree(target, plan.region, size), Ok(tree));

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
    // A password field takes text the same way; what is in it is not read.
    let chars = status("FREEFALL_FIXTURE_STATUS")["password_chars"].as_u64().unwrap();
    assert_eq!(ax.act(target, pw[0], &AxAction::Insert("x9".into())), Ok("ax-insert"));
    wait_for("the password", || {
        status("FREEFALL_FIXTURE_STATUS")["password_chars"] == chars + 2
    });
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

    // 7. The whole client against the real brain (fake model), Private mode,
    //    with the app on the second of two monitors. Another window of it was
    //    minimized on the first one.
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
        let desk = Desk::new();
        let names = [([900, 380], true), ([0, 900], false)].map(|(at, primary)| desk.monitor(at, primary));
        let minimized = desk.minimized([950, 100, 200, 200], target.pid);
        let real = freefall_linux::real_backends(Mode::DryRun, Some("freefall-fixture"), None).unwrap_or_else(|err| {
            let x11 = X11::connect().unwrap().candidates(&ProcProbe);
            let atspi = DbusSource::connect().map(|mut d| d.app_names()).unwrap_or_default();
            panic!("{err}\nX11 candidates: {x11:?}\nAT-SPI apps: {atspi:?}")
        });
        assert_eq!(real.target, Some(target), "--private resolved to the fixture");
        let shown = real.backends.capture.display_bounds(1).unwrap();
        assert_eq!(shown, [900.0, 0.0, 380.0, 800.0], "the app is not on the first one");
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
            added: None,
            note: None,
        };
        let out = runner::run_with(freefall_linux::CLIENT_NAME, &args, real.backends, hooks).unwrap();
        drop(brain.stdin.take());
        let _ = brain.wait();
        for name in names {
            desk.no_monitor(name);
        }
        desk.close(minimized);
        assert!(out[0].starts_with("session "), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("timed out")), "{out:?}");
    }
}
