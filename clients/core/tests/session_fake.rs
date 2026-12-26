//! A whole client session against a scripted brain in memory, with the fake
//! OS backends. Nothing on this machine is captured or touched.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{AxAction, Input};
use freefall_client_core::fakes::{self, FakeConfirmer, FakeHandles};
use freefall_client_core::media;
use freefall_client_core::picture::Pixels;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{AxNode, CaptureScope, TargetBinding};
use freefall_client_core::protocol::*;
use freefall_client_core::safety::{Decision, UserEvent, UserEventKind};
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event from the client (binary frames are returned as `media`).
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, ts, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "ts": ts, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    /// The next frame, which came as pixels: its seq, the seq of the frame it
    /// changes (0: none), its size, and x, y, width, height of each area.
    fn pixels(&mut self) -> (u32, u32, [u16; 2], Vec<[u16; 4]>) {
        let Some(Incoming::Binary(b)) = self.0.recv(T).unwrap() else {
            panic!("no frame");
        };
        let (kind, _, seq, data) = media::decode(&b).unwrap();
        assert_eq!(kind, media::MediaKind::ScreenPixels);
        assert_eq!(self.expect("media.frame.meta")["seq"], json!(seq));
        let short = |at: usize| u16::from_be_bytes([data[at], data[at + 1]]);
        let (mut at, mut areas) = (8, vec![]);
        while at < data.len() {
            let area = [0, 2, 4, 6].map(|i| short(at + i));
            at += 8 + usize::from(area[2]) * usize::from(area[3]) * 3;
            areas.push(area);
        }
        let base = u32::from_be_bytes(data[..4].try_into().unwrap());
        (seq, base, [short(4), short(6)], areas)
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session(mode: Mode, private: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    session_with(mode, private, |_| {})
}

fn session_with(
    mode: Mode,
    private: bool,
    tweak: impl FnOnce(&mut ClientConfig),
) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    if private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    }
    tweak(&mut cfg);
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    assert_eq!(create["mode"], json!(mode.as_str()));
    (c, brain, handles)
}

fn command(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> Vec<Value> {
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone()
}

fn button(title: &str, rect: [i64; 4], enabled: bool) -> AxNode {
    AxNode {
        role: "button".into(),
        title: Some(title.into()),
        enabled,
        owner: Some(APP),
        rect,
        ..Default::default()
    }
}

#[test]
fn password_manager_windows_are_hidden_from_every_frame_unless_turned_off() {
    // A 1Password-like window over the FixtureApp window, and one off the display.
    let vault = [200.0, 150.0, 300.0, 200.0];
    for private in [false, true] {
        let (mut c, mut brain, h) = session(Mode::DryRun, private);
        h.password_managers
            .borrow_mut()
            .extend([vault, [5000.0, 0.0, 10.0, 10.0]]);
        assert!(c.capture_once().unwrap());
        brain.expect("media");
        assert_eq!(h.plans.borrow().last().unwrap().hide, vec![vault], "private={private}");
        // Every read, before and after the grab, is for the frame's own app.
        let target = private.then_some(APP.pid);
        assert!(h.vault_targets.borrow().len() >= 2);
        assert!(
            h.vault_targets.borrow().iter().all(|t| *t == target),
            "private={private}"
        );
    }
    let (mut c, mut brain, h) = session_with(Mode::DryRun, false, |cfg| cfg.hide_password_managers = false);
    h.password_managers.borrow_mut().push(vault);
    h.opens_during_grab.borrow_mut().push([0.0, 0.0, 50.0, 50.0]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert!(h.plans.borrow().last().unwrap().hide.is_empty());
    assert!(
        h.hidden.borrow().last().unwrap().is_empty(),
        "turned off: nothing read after the grab either"
    );
}

fn grey(width: u32, height: u32) -> Pixels {
    let rgb = vec![128; width as usize * height as usize * 3];
    Pixels { width, height, rgb }
}

/// A session whose brain takes frames as pixels, and a screen that has them.
fn pixel_session() -> (Client<MemTransport>, Brain, FakeHandles) {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    brain.say(
        "session.created",
        json!({"session": "s_1", "brain": "freefall/0.2", "pixels": true}),
    );
    c.pump(T).unwrap();
    *h.pixels.borrow_mut() = Some(grey(640, 400));
    (c, brain, h)
}

fn paint(h: &FakeHandles, x: usize, y: usize) {
    let mut p = h.pixels.borrow_mut();
    let p = p.as_mut().unwrap();
    p.rgb[(y * p.width as usize + x) * 3] ^= 0xff;
}

#[test]
fn a_brain_that_takes_pixels_gets_only_what_changed() {
    let (mut c, mut brain, h) = pixel_session();
    let whole = vec![[0, 0, 640, 400]];
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (1, 0, [640, 400], whole.clone()));
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (2, 1, [640, 400], vec![]), "a still screen");
    paint(&h, 10, 20);
    paint(&h, 639, 399);
    c.capture_once().unwrap();
    assert_eq!(
        brain.pixels(),
        (3, 2, [640, 400], vec![[10, 20, 1, 1], [639, 399, 1, 1]])
    );
    // The screen gets another size in the middle: all of it.
    *h.pixels.borrow_mut() = Some(grey(400, 640));
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (4, 0, [400, 640], vec![[0, 0, 400, 640]]));
    // The brain did not take a frame, and one was on its way already.
    c.capture_once().unwrap();
    assert_eq!(brain.pixels().1, 4);
    brain.say(
        "error",
        json!({"code": "bad_event", "message": "Invalid event or busy session"}),
    );
    c.pump(T).unwrap();
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (6, 0, [400, 640], vec![[0, 0, 400, 640]]));
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (7, 6, [400, 640], vec![]));
    // Another session, from a brain that started again: it has no picture.
    let created = |pixels: Value| json!({"session": "s_2", "brain": "freefall/0.2", "pixels": pixels});
    brain.say("session.created", created(json!(true)));
    c.pump(T).unwrap();
    c.capture_once().unwrap();
    assert_eq!(brain.pixels(), (8, 0, [400, 640], vec![[0, 0, 400, 640]]));
    // And one from an older brain, which cannot take pixels.
    brain.say("session.created", created(Value::Null));
    c.pump(T).unwrap();
    c.capture_once().unwrap();
    assert_eq!(brain.expect("media")["kind"], json!(1));
}

#[test]
fn a_frame_of_pixels_says_whether_the_screen_changed() {
    // The runner stops the quick pictures sooner after a change.
    let (mut c, mut brain, h) = pixel_session();
    let changed = |c: &mut Client<MemTransport>| {
        assert!(c.capture_quick().unwrap());
        c.picture_changed()
    };
    assert!(changed(&mut c), "the first one");
    assert!(!changed(&mut c));
    paint(&h, 10, 20);
    assert!(changed(&mut c));
    assert!(!changed(&mut c));
    // The same picture sent whole again is no change.
    let error = json!({"code": "bad_event", "message": "Invalid event or busy session"});
    while !brain.idle() {}
    brain.say("error", error);
    c.pump(T).unwrap();
    assert!(!changed(&mut c));
    // The backend has only JPEGs from now on.
    *h.pixels.borrow_mut() = None;
    assert!(changed(&mut c));
    assert!(!changed(&mut c));
}

/// A session with an app whose elements are read on their own thread (once
/// `ax_may_end` allows it), after its first frame.
fn quick_session(pixels: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    if pixels {
        brain.say(
            "session.created",
            json!({"session": "s_1", "brain": "freefall/0.2", "pixels": true}),
        );
        c.pump(T).unwrap();
        *h.pixels.borrow_mut() = Some(grey(640, 400));
    }
    *h.ax_may_end.borrow_mut() = Some(9);
    h.tree.borrow_mut().extend(login_tree());
    frame(&mut c, &mut brain);
    assert_eq!(brain.expect("ax.elements")["frame_seq"], json!(1));
    (c, brain, h)
}

/// Another picture, right after an action.
fn quick(c: &mut Client<MemTransport>, brain: &mut Brain) {
    assert!(c.capture_quick().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
}

/// The screen shows something else from now on.
fn redraw(h: &FakeHandles, i: u8) {
    if h.pixels.borrow().is_some() {
        paint(h, usize::from(i), 0);
    } else {
        *h.pictures.borrow_mut() = vec![Ok(vec![i]); 20].into();
    }
}

#[test]
fn quick_pictures_read_the_elements_again_only_when_the_screen_changed() {
    for pixels in [false, true] {
        let (mut c, mut brain, h) = quick_session(pixels);
        let reads = || h.ax_reads.borrow().len();
        let table = |c: &mut Client<MemTransport>, brain: &mut Brain| {
            c.pump(Duration::ZERO).unwrap();
            let t = brain.expect("ax.elements");
            assert!(brain.idle());
            (t["frame_seq"].as_u64().unwrap(), t["unchanged"] == json!(true))
        };
        // Nothing changes: every picture has its list and none is read.
        for seq in 2..6 {
            quick(&mut c, &mut brain);
            assert_eq!(table(&mut c, &mut brain), (seq, true));
        }
        assert_eq!(reads(), 1);
        // The slow pictures always read: an app can change what a picture does not show.
        frame(&mut c, &mut brain);
        assert_eq!(table(&mut c, &mut brain), (6, true));
        assert_eq!(reads(), 2);
        let rest = || std::thread::sleep(Duration::from_millis(100)); // see the next test
        rest();
        // Another picture, then two like it while the elements are read: one read, for the newest of them.
        *h.ax_may_end.borrow_mut() = Some(0);
        h.tree.borrow_mut().push(button("New", [100, 350, 80, 30], true));
        redraw(&h, 1);
        for _ in 0..3 {
            quick(&mut c, &mut brain);
        }
        *h.ax_may_end.borrow_mut() = Some(1);
        assert_eq!(table(&mut c, &mut brain), (9, false));
        assert_eq!(reads(), 3);
        // The app does not answer: its empty list is no other picture's.
        *h.ax_may_end.borrow_mut() = Some(9);
        *h.ax_fail.borrow_mut() = Some("at-spi: the app does not answer".into());
        rest();
        redraw(&h, 2);
        quick(&mut c, &mut brain);
        assert_eq!(table(&mut c, &mut brain), (10, false));
        *h.ax_fail.borrow_mut() = None;
        quick(&mut c, &mut brain);
        assert_eq!(table(&mut c, &mut brain), (11, false));
        assert_eq!(reads(), 5);
        // The window moved, and shows the same.
        rest();
        h.windows.borrow_mut()[0].rect[0] += 40.0;
        quick(&mut c, &mut brain);
        table(&mut c, &mut brain);
        assert_eq!(reads(), 6);
    }
}

#[test]
fn a_screen_that_goes_on_changing_has_its_elements_read_now_and_then() {
    for own_thread in [true, false] {
        let (mut c, mut brain, h) = quick_session(true);
        if !own_thread {
            *h.ax_may_end.borrow_mut() = None;
        }
        // A spinner: thirty pictures at once, every one another.
        let reads = || h.ax_reads.borrow().len();
        for i in 1..=30 {
            redraw(&h, i);
            assert!(c.capture_quick().unwrap());
            c.pump(Duration::ZERO).unwrap();
        }
        assert!((2..=3).contains(&reads()), "{} for 30 pictures", reads());
        // Later the newest one gets its list, without another picture.
        std::thread::sleep(Duration::from_millis(160));
        c.pump(Duration::ZERO).unwrap();
        c.pump(Duration::ZERO).unwrap();
        let mut last = 0;
        while let Ok(Some(m)) = brain.0.recv(Duration::from_millis(20)) {
            if let Incoming::Text(t) = m
                && let v = serde_json::from_str::<Value>(&t).unwrap()
                && v["type"] == json!("ax.elements")
            {
                last = v["data"]["frame_seq"].as_u64().unwrap();
            }
        }
        assert_eq!(last, 31);
        // After the next action the first change is read at once again.
        let r = command(&mut brain, &mut c, json!([bg("c1", "click 150 215")]));
        assert_eq!(r[0]["ok"], json!(true), "{r:?}");
        let before = reads();
        redraw(&h, 35);
        quick(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        assert_eq!(reads(), before + 1);
        while !brain.idle() {}
        // It stands still: read at once.
        let before = reads();
        for i in [40, 41] {
            redraw(&h, i);
            quick(&mut c, &mut brain);
        }
        while !brain.idle() {}
        assert!(c.capture_quick().unwrap());
        c.pump(Duration::ZERO).unwrap();
        c.pump(Duration::ZERO).unwrap();
        assert_eq!(reads(), before + 1);
    }
}

#[test]
fn the_picture_the_brain_takes_of_a_changing_screen_has_its_list_at_once() {
    // The first one taken 0.1 s after the first change (ring.wait_settled).
    let (mut c, mut brain, h) = quick_session(true);
    let (first, mut taken) = (Instant::now(), None);
    let mut lists = vec![];
    for i in 1..=5 {
        redraw(&h, i);
        // A busy computer may take them later: number 5 comes after 105 ms.
        if first.elapsed() >= Duration::from_millis(101) {
            taken.get_or_insert(i + 1);
        }
        quick(&mut c, &mut brain);
        let next = first + Duration::from_millis(35 * u64::from(i));
        while Instant::now() < next {
            c.pump(Duration::from_millis(5)).unwrap();
        }
        while let Some(m) = brain.0.recv(Duration::ZERO).unwrap() {
            let Incoming::Text(t) = m else { continue };
            lists.push(serde_json::from_str::<Value>(&t).unwrap()["data"]["frame_seq"].clone());
        }
    }
    assert_eq!(lists, [json!(2), json!(taken.unwrap())]);
}

#[test]
fn elements_that_wait_to_be_read_are_dropped_when_the_app_ends() {
    let (mut c, mut brain, h) = quick_session(true);
    redraw(&h, 1);
    quick(&mut c, &mut brain);
    c.pump(Duration::ZERO).unwrap();
    brain.expect("ax.elements");
    redraw(&h, 2);
    quick(&mut c, &mut brain); // its elements are not due yet
    let reads = h.ax_reads.borrow().len();
    h.alive.borrow_mut().clear();
    assert!(!c.capture_quick().unwrap());
    std::thread::sleep(Duration::from_millis(160));
    // And the client does not spin while it waits for the brain.
    for _ in 0..2 {
        let asked = Instant::now();
        c.pump(Duration::from_millis(50)).unwrap();
        assert!(asked.elapsed() >= Duration::from_millis(45), "{:?}", asked.elapsed());
    }
    assert_eq!(h.ax_reads.borrow().len(), reads);
}

#[test]
fn a_command_does_not_wait_while_quick_pictures_have_elements_read() {
    let (mut c, mut brain, h) = quick_session(true);
    *h.ax_may_end.borrow_mut() = Some(0); // an app that takes its time
    std::thread::sleep(Duration::from_millis(100));
    for i in 1..20 {
        redraw(&h, i);
        quick(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        let r = command(&mut brain, &mut c, json!([bg("c1", "click 150 215")]));
        assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    }
    assert_eq!(h.ax_reads.borrow().len(), 1, "none was waited for");
    // Then the one under way, and one for the newest picture.
    std::thread::sleep(Duration::from_millis(100));
    *h.ax_may_end.borrow_mut() = Some(9);
    for seq in [2, 20] {
        c.pump(Duration::ZERO).unwrap();
        assert_eq!(brain.expect("ax.elements")["frame_seq"], json!(seq));
    }
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle());
    assert_eq!(h.ax_reads.borrow().len(), 3);
}

#[test]
fn a_password_manager_is_hidden_from_every_quick_picture() {
    for pixels in [false, true] {
        let (mut c, mut brain, h) = quick_session(pixels);
        let last = || {
            let hidden = h.hidden.borrow().last().unwrap().clone();
            (h.plans.borrow().last().unwrap().hide.clone(), hidden)
        };
        let (vault, prompt) = ([200.0, 150.0, 300.0, 200.0], [600.0, 100.0, 200.0, 120.0]);
        let quick = |c: &mut Client<MemTransport>, brain: &mut Brain| {
            while !brain.idle() {} // the elements
            quick(c, brain);
        };
        quick(&mut c, &mut brain);
        assert_eq!(last(), (vec![], vec![]));
        // One opens between two pictures, then another one during a picture.
        h.password_managers.borrow_mut().push(vault);
        quick(&mut c, &mut brain);
        assert_eq!(last(), (vec![vault], vec![vault, vault]));
        h.opens_during_grab.borrow_mut().push(prompt);
        quick(&mut c, &mut brain);
        assert_eq!(last(), (vec![vault], vec![vault, vault, prompt]));
        quick(&mut c, &mut brain);
        assert_eq!(last().0, vec![vault, prompt]);
        // One that is dragged: no picture at all until it stands still.
        while !brain.idle() {}
        let grabs = *h.grabs.borrow();
        *h.vaults_move.borrow_mut() = true;
        assert!(!c.capture_quick().unwrap());
        assert_eq!(*h.grabs.borrow(), grabs);
        assert!(brain.idle());
        *h.vaults_move.borrow_mut() = false;
        quick(&mut c, &mut brain);
        assert_eq!(last().0, *h.password_managers.borrow());
    }
}

#[test]
fn frames_are_jpegs_unless_both_sides_can_do_pixels() {
    // A brain that does not say it takes them.
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    *h.pixels.borrow_mut() = Some(grey(640, 400));
    c.capture_once().unwrap();
    assert_eq!(brain.expect("media")["kind"], json!(1));
    // A screen that stops giving them: from then on JPEGs, not in turns.
    let (mut c, mut brain, h) = pixel_session();
    c.capture_once().unwrap();
    brain.pixels();
    *h.pixels.borrow_mut() = None;
    for _ in 0..2 {
        c.capture_once().unwrap();
        assert_eq!(brain.expect("media")["kind"], json!(1));
        brain.expect("media.frame.meta");
        *h.pixels.borrow_mut() = Some(grey(640, 400));
    }
}

#[test]
fn a_password_manager_is_hidden_from_a_frame_of_pixels_too() {
    let (mut c, mut brain, h) = pixel_session();
    let (vault, prompt) = ([200.0, 150.0, 300.0, 200.0], [600.0, 100.0, 200.0, 120.0]);
    h.password_managers.borrow_mut().push(vault);
    h.opens_during_grab.borrow_mut().push(prompt);
    c.capture_once().unwrap();
    brain.pixels();
    assert_eq!(h.plans.borrow().last().unwrap().hide, vec![vault]);
    assert_eq!(*h.hidden.borrow().last().unwrap(), vec![vault, vault, prompt]);
}

#[test]
fn a_password_manager_that_opens_during_the_grab_is_hidden_too() {
    // The list is read before the grab and again after it: a window that
    // came up in between is blacked out in this frame, not the next one.
    let (vault, prompt) = ([200.0, 150.0, 300.0, 200.0], [600.0, 100.0, 200.0, 120.0]);
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    h.password_managers.borrow_mut().push(vault);
    h.opens_during_grab.borrow_mut().push(prompt);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(h.plans.borrow().last().unwrap().hide, vec![vault]);
    assert_eq!(*h.hidden.borrow().last().unwrap(), vec![vault, vault, prompt]);
}

#[test]
fn a_password_manager_that_just_moved_or_closed_is_off_the_screen_before_the_picture() {
    // The screen shows its old place until the compositor draws again.
    let (mut c, _brain, h) = session(Mode::DryRun, false);
    let mut shot = |looks: u32, waits: bool, what: &str| {
        let (before, asked) = (*h.vault_looks.borrow(), Instant::now());
        assert!(c.capture_once().unwrap());
        assert_eq!(*h.vault_looks.borrow() - before, looks, "{what}");
        assert!(!waits || asked.elapsed() >= Duration::from_millis(50), "{what}");
    };
    shot(2, false, "none: before the picture and after it");
    h.password_managers.borrow_mut().push([200.0, 150.0, 300.0, 200.0]);
    shot(3, true, "opened");
    shot(2, false, "still there");
    h.password_managers.borrow_mut()[0][0] = 400.0;
    shot(3, true, "moved");
    assert_eq!(h.plans.borrow().last().unwrap().hide, [[400.0, 150.0, 300.0, 200.0]]);
    h.password_managers.borrow_mut().clear();
    shot(3, true, "closed");
    shot(2, false, "still closed");
    // One that is being dragged: no picture, said in the log, and one again after it.
    h.password_managers.borrow_mut().push([0.0, 150.0, 300.0, 200.0]);
    *h.vaults_move.borrow_mut() = true;
    let grabs = *h.grabs.borrow();
    assert!(!c.capture_once().unwrap());
    assert_eq!(*h.grabs.borrow(), grabs);
    assert_eq!(c.log, ["no frame: a password manager window keeps moving"]);
    *h.vaults_move.borrow_mut() = false;
    assert!(c.capture_once().unwrap());
    assert_eq!(*h.grabs.borrow(), grabs + 1);
}

#[test]
fn frames_say_they_were_captured_after_the_inputs_before_them() {
    // The brain's settle counts a frame captured after a command's `at` as
    // showing that command, even when the frame beats the acknowledgement.
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let first = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"}]),
    );
    let at = r[0]["at"].as_f64().unwrap();
    assert!(first <= at);
    std::thread::sleep(Duration::from_millis(2));
    assert!(c.capture_once().unwrap());
    let ts = brain.expect("media")["ts"].as_f64().unwrap();
    let captured = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    assert!(at < captured && captured <= ts, "{at} < {captured} <= {ts}");
}

#[test]
fn keyboard_and_text_commands_do_not_require_a_frame_mapping() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "type", "line": "type \"abc\"", "frame_seq": 9999, "mode": "dry-run"},
            {"cmd_id": "press", "line": "press win", "frame_seq": 9999, "mode": "dry-run"},
            {"cmd_id": "hold", "line": "hold shift", "frame_seq": 9999, "mode": "dry-run"},
            {"cmd_id": "release", "line": "release shift", "frame_seq": 9999, "mode": "dry-run"},
            {"cmd_id": "click", "line": "click 10 20", "frame_seq": 9999, "mode": "dry-run"}
        ]),
    );
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(r[0]["observed"]["planned"], json!(["unicode 3 chars"]));
    assert_eq!(r[1]["ok"], json!(true), "{r:?}");
    assert_eq!(r[1]["observed"]["planned"], json!(["key_down cmd", "key_up cmd"]));
    assert_eq!(r[2]["ok"], json!(true), "{r:?}");
    assert_eq!(r[2]["observed"]["planned"], json!(["key_down shift"]));
    assert_eq!(r[3]["ok"], json!(true), "{r:?}");
    assert_eq!(r[3]["observed"]["planned"], json!(["key_up shift"]));
    let pointer = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "click", "line": "click 10 20", "frame_seq": 9999, "mode": "dry-run"}]),
    );
    assert_eq!(pointer[0]["error"], json!("no_frame_mapping"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts input");
}

#[test]
fn a_reply_still_finds_its_frame_and_its_elements_after_a_thousand_pictures() {
    // More than ten seconds of actions one after the other.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    h.tree.borrow_mut().push(button("0", [100, 400, 80, 30], true));
    for i in 0..1000u16 {
        h.pictures.borrow_mut().push_back(Ok((i / 2).to_be_bytes().to_vec()));
        h.tree.borrow_mut()[1].title = Some((i / 5).to_string()); // 200 lists
        assert!(c.capture_quick().unwrap());
        assert_eq!(c.picture_changed(), i % 2 == 0, "each picture twice");
    }
    while !brain.idle() {}
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"},
            {"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "mode": "background", "element": {"table": "t1", "n": 1}},
        ]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
}

#[test]
fn commands_inherit_the_batch_frame_unless_they_name_their_own() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], 1);
    brain.expect(ev::FRAME_META);
    let mut send = |batch| {
        brain.say(ev::COMMANDS, batch);
        c.pump(T).unwrap();
        brain.expect(ev::COMMAND_RESULTS)["results"].take()
    };

    let results = send(json!({"frame_seq": 1, "cmds": [
        {"cmd_id": "batch", "line": "click 10 20"},
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 99},
        {"cmd_id": "own", "line": "click 10 20", "frame_seq": 0, "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true, "{results}");
    assert_eq!(results[0]["observed"]["planned"][0], "mouse_move 10.5 20.5");
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[2]["error"], "no_frame_mapping");

    let results = send(json!({"frame_seq": 99, "cmds": [
        {"cmd_id": "override", "line": "click 10 20", "frame_seq": 1},
        {"cmd_id": "unavailable", "line": "click 10 20", "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");

    let results = send(json!({"cmds": [
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 1},
        {"cmd_id": "missing", "line": "click 10 20"}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn full_screen_dry_run_plans_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!((meta["width"].clone(), meta.get("region")), (json!(1280), None));
    assert!(brain.idle(), "no element table without a bound target");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c2", "line": "type \"hello\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "say \"hi\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c4", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "c5", "line": "click 640 360", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c6", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": {"table": "t1", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(
        r[0]["observed"]["planned"],
        json!(["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"])
    );
    assert_eq!(r[1]["observed"]["planned"], json!(["unicode 5 chars"]));
    assert_eq!(r[2]["observed"]["via"], json!("noop"));
    assert_eq!(r[3]["error"], json!("no_frame_mapping"));
    assert!(r[4]["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert_eq!(r[5]["error"], json!("no_target_app"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts");
    assert!(h.ax_reads.borrow().is_empty(), "no app is read without a target");
}

#[test]
fn without_a_way_to_ask_the_answer_is_no_and_queries_never_read_other_apps() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    brain.say(
        "confirm.request",
        json!({"confirm_id": "k1", "summary": "Send it?", "countdown_s": 60}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": false, "answered": false})
    );
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("ax.result"),
        json!({"query_id": "q1", "app": null, "elements": []})
    );
    assert!(h.ax_reads.borrow().is_empty());
}

#[test]
fn private_background_session_acts_on_the_target_without_the_pointer() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().extend([
        button("Search", [600, 300, 80, 30], true),
        button("Later", [100, 100, 80, 30], false),
    ]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]));
    assert_eq!(meta["windows"], json!(1));
    let table = brain.expect("ax.elements");
    assert_eq!(table["table"], json!("t1"));
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["enabled"], json!(false));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert_eq!(brain.expect("ax.elements")["unchanged"], json!(true));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "type #1 \"Jev\"", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c3", "line": "press #2", "frame_seq": 2, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 2, "mode": "background", "element": {"table": "t9", "n": 1}},
            {"cmd_id": "c5", "line": "click 10 10", "frame_seq": 2, "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[1]["observed"]["via"], json!("ax-insert"));
    assert_eq!(r[2]["error"], json!("element_disabled"));
    assert_eq!(r[3]["error"], json!("stale_target"));
    assert_eq!(r[4]["observed"]["via"], json!("pid-events"));
    assert_eq!(h.acted.borrow().len(), 2);
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Background));

    // The element moved: the old table no longer holds.
    h.tree.borrow_mut()[0].rect = [10, 10, 80, 30];
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c6", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]),
    );
    assert_eq!(r[0]["error"], json!("stale_target"));
    // Queries answer with the target's elements only.
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"].as_array().unwrap().len(), 2);
    assert!(h.ax_reads.borrow().iter().all(|b| *b == APP));
}

#[test]
fn background_refuses_focus_stealing_element_lines_and_says_why() {
    // #747: in Background mode a focus line, or a press on a text field (which
    // focuses it), would pull the target to the front. The client refuses it
    // before the backend is called, and the refusal goes back to the brain as
    // a failed result with a reason, never dropped.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let field = AxNode {
        role: "field".into(),
        title: Some("Name".into()),
        enabled: true,
        owner: Some(APP),
        rect: [300, 400, 200, 30],
        ..Default::default()
    };
    h.tree
        .borrow_mut()
        .extend([button("Search", [600, 300, 80, 30], true), field]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["role"], json!("field"));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "focus #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "press #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c3", "line": "focus #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c5", "line": "type #2 \"Ada\"", "frame_seq": 1, "mode": "background", "element": el(2)},
        ]),
    );
    assert_eq!(r.len(), 5, "every line gets a result: {r:?}");
    for (i, id) in ["c1", "c2", "c3"].iter().enumerate() {
        assert_eq!(r[i]["cmd_id"], json!(id));
        assert_eq!(r[i]["ok"], json!(false), "{id} is refused: {}", r[i]);
        let why = r[i]["error"].as_str().expect("a refusal carries its reason");
        assert!(why.starts_with("background_focus: "), "{why}");
        assert!(why.contains("Drive mode"), "the reason says what to do instead: {why}");
    }
    // Pressing a button and typing into a field still run in Background.
    assert_eq!(r[3]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[4]["observed"]["via"], json!("ax-insert"));
    let acted = h.acted.borrow();
    assert_eq!(acted.len(), 2, "the refused lines never reached the backend: {acted:?}");
    assert!(acted.iter().all(|(_, a)| *a != AxAction::Focus));
}

#[test]
fn private_capture_stops_for_good_when_the_pid_is_reused() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    h.alive.borrow_mut().insert(APP.pid, 999); // same pid, another process
    assert!(!c.capture_once().unwrap());
    h.alive.borrow_mut().insert(APP.pid, APP.start_time);
    assert!(!c.capture_once().unwrap(), "latched");
    assert!(brain.idle(), "nothing sent after the guard tripped");
    assert_eq!(*h.grabs.borrow(), 2);
    assert!(c.log.iter().any(|l| l.contains("pid was reused")));
}

#[test]
fn escape_twice_nacks_and_stops_every_later_command() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let esc = |t| UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert!(c.stopped());
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]),
    );
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.posted.borrow().is_empty());
    assert!(!c.capture_once().unwrap());
}

#[test]
fn guide_mode_refuses_every_acting_command_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::Guide, true);
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    let el = json!({"table": "t1", "n": 1});
    // A brain (buggy or compromised) sending acting lines in guide: every one refused here.
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c2", "line": "press return", "frame_seq": 1},
            {"cmd_id": "c3", "line": "type \"hi\"", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c5", "line": "focus #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c6", "line": "scroll 10 10 0 3", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c7", "line": "say \"It is the blue button\"", "frame_seq": 1, "mode": "guide"},
        ]),
    );
    for res in &r[..6] {
        assert_eq!(res["ok"], json!(false), "{res}");
        assert_eq!(res["error"], json!("bad_command: guide mode never acts"), "{res}");
    }
    assert_eq!(r[6]["observed"]["via"], json!("noop"), "say is not input");
    assert!(h.posted.borrow().is_empty(), "nothing posted in guide");
    assert!(h.acted.borrow().is_empty(), "no accessibility action in guide");
}

#[test]
fn windows_private_session_announces_the_selected_display_before_the_first_frame() {
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};

    struct Screens(fakes::FakeCapture);

    impl Capture for Screens {
        fn displays(&self) -> Vec<DisplayInfo> {
            let screen = |id, origin| DisplayInfo {
                id,
                origin,
                ..self.0.display.clone()
            };
            vec![
                screen(1, [0.0, 0.0]),
                screen(3, [1280.0, 0.0]),
                screen(7, [-1280.0, -200.0]),
            ]
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            let d = self.displays().into_iter().find(|d| d.id == display)?;
            Some([d.origin[0], d.origin[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            vec![WindowInfo {
                owner: APP,
                rect: [-1280.0, -200.0, 1280.0, 800.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.0.grab(display, plan)
        }
    }

    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Screens(fakes::FakeCapture {
        owner: Some(APP),
        ..Default::default()
    }));
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 7,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    let create: SessionCreate = serde_json::from_value(brain.expect("session.create")).unwrap();
    assert_eq!(create.displays.iter().map(|d| d.id).collect::<Vec<_>>(), [7, 1, 3]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["display"], 7);
    assert_eq!(meta["region"], json!([-1280.0, -200.0, 1280.0, 800.0]));
    brain.expect("ax.elements");
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "p", "line": "click 10 10", "frame_seq": 1, "mode": "dry-run"}]),
    );
    assert_eq!(r[0]["observed"]["planned"][0], "mouse_move -1269.5 -189.5");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn each_capture_cycle_reads_the_live_display_layout() {
    // Public #748: a monitor moved after startup. The session refreshes the
    // layout before it reads bounds, so the frame's region follows the
    // monitor instead of the startup coordinates (Private mode found no
    // target window there before).
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Moving {
        inner: fakes::FakeCapture,
        /// Where the OS has the monitor now; `live` catches up on refresh.
        os: Rc<Cell<[f64; 2]>>,
        live: [f64; 2],
    }

    impl Capture for Moving {
        fn refresh(&mut self) {
            self.live = self.os.get();
        }
        fn displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                origin: self.live,
                ..self.inner.display.clone()
            }]
        }
        fn display_bounds(&self, _display: u32) -> Option<[f64; 4]> {
            let d = &self.inner.display;
            Some([self.live[0], self.live[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            // Windows are always read live, as on Windows.
            let o = self.os.get();
            vec![WindowInfo {
                owner: APP,
                rect: [o[0] + 10.0, o[1] + 10.0, 400.0, 300.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.inner.grab(display, plan)
        }
    }

    let os = Rc::new(Cell::new([0.0, 0.0]));
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, _h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Moving {
        inner: fakes::FakeCapture {
            owner: Some(APP),
            ..Default::default()
        },
        os: os.clone(),
        live: [0.0, 0.0],
    });
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([2.0, 2.0, 416.0, 316.0])
    );
    brain.expect("ax.elements");

    // The user moves the monitor 1280 points right and 200 down. The
    // window keeps its place on it; the region (8 points of padding)
    // follows.
    os.set([1280.0, 200.0]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([1282.0, 202.0, 416.0, 316.0])
    );
}

#[test]
fn session_create_carries_the_platform() {
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(
        ClientConfig::new("freefall-windows/0.1"),
        client_end,
        fakes::backends(None).0,
    );
    c.start(Duration::from_secs(1)).unwrap();
    assert_eq!(brain.expect("session.create")["platform"], json!("windows"));
    let (_, mut brain2) = {
        let (client_end, brain_end) = mem_pair();
        let mut b = Brain(brain_end);
        b.say("session.created", json!({"session": "s_2", "brain": "freefall/0.2"}));
        let mut c = Client::new(
            ClientConfig::new("freefall-test/0.1"),
            client_end,
            fakes::backends(None).0,
        );
        c.start(Duration::from_secs(1)).unwrap();
        (c, b)
    };
    assert_eq!(
        brain2.expect("session.create").get("platform"),
        None,
        "absent means macos"
    );
}

fn drive_session() -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    (c, brain, handles)
}

fn cmd(id: &str, line: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "drive"})
}

/// A monitor that hands out one batch of user events per poll, in order.
fn monitor(polls: Vec<Vec<UserEvent>>) -> Box<dyn FnMut() -> Vec<UserEvent>> {
    let mut polls = polls.into_iter();
    Box::new(move || polls.next().unwrap_or_default())
}

const CLICK: UserEvent = UserEvent {
    kind: UserEventKind::MouseDown,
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
fn escape_twice_releases_what_the_agent_holds() {
    let (mut c, mut brain, h) = drive_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "hold control"), cmd("c2", "hold mouse")]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert_eq!(h.held.borrow().names(), ["control", "mouse_left"]);
    c.on_user_event(esc(1.0)).unwrap();
    // The first Esc while the agent holds keys is already a takeover: it lets go.
    let first = brain.expect("computer.input.nack");
    assert_eq!(first["scope"], json!("user-input"));
    assert_eq!(first["released"], json!(["control", "mouse_left"]));
    assert_eq!(c.on_user_event(esc(1.3)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert!(h.held.borrow().is_empty());
    let posted = h.posted.borrow();
    let tail: Vec<String> = posted.iter().rev().take(2).map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        tail,
        ["key_up control", "mouse_up left"],
        "button up, then the key, actually posted"
    );
}

#[test]
fn a_stop_mid_drag_lets_go_where_the_button_went_down() {
    // Esc twice, a takeover or exit while the agent drags: letting go over
    // whatever the pointer was dragged onto would fire it.
    let lines = ["move 10 72", "hold mouse", "move 640 360"];
    for stop in ["esc", "exit"] {
        let (mut c, mut brain, h) = drive_session();
        let batch: Vec<Value> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| cmd(&format!("c{i}"), l))
            .collect();
        let r = command(&mut brain, &mut c, json!(batch));
        assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
        let down = h.posted.borrow()[0].1.to_string(); // the move before the button went down
        if stop == "esc" {
            c.on_user_event(esc(1.0)).unwrap();
        } else {
            drop(c);
        }
        let posted = h.posted.borrow();
        let tail: Vec<String> = posted.iter().rev().take(2).rev().map(|(_, e)| e.to_string()).collect();
        assert_eq!(tail, [down.as_str(), "mouse_up left"], "{stop}");
        assert!(h.held.borrow().is_empty());
    }
    // The brain's own `release all` ends the drag where the pointer is.
    let (mut c, mut brain, h) = drive_session();
    let mut batch: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| cmd(&format!("c{i}"), l))
        .collect();
    batch.push(cmd("c9", "release all"));
    command(&mut brain, &mut c, json!(batch));
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(posted.len(), 4, "{posted:?}"); // no move back
    assert_eq!(posted[3], "mouse_up left");
}

#[test]
fn takeover_fires_while_a_batch_runs_and_the_rest_never_runs() {
    let (mut c, mut brain, h) = drive_session();
    // Nothing before c1; the user clicks before c2.
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK]]));
    brain.say(
        "computer.commands",
        json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "press a"), cmd("c3", "press b")]}),
    );
    c.pump(T).unwrap();
    let nack = brain.expect("computer.input.nack");
    assert_eq!(
        nack,
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results[0]["ok"], json!(true));
    for r in &results[1..] {
        assert_eq!(r["error"], json!("bad_command: interrupted by the user"));
    }
    let keys: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        keys,
        ["key_down shift", "key_up shift"],
        "c2 and c3 never posted, shift let go"
    );
}

#[test]
fn escape_twice_mid_batch_stops_before_the_next_command_in_any_mode() {
    // Background: takeover is off, Esc twice still stops the batch at once.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![esc(1.0), esc(1.2)]]));
    let bg = |id: &str, n: u32| json!({"cmd_id": id, "line": format!("click {n} {n}"), "frame_seq": 1, "mode": "background"});
    brain.say(
        "computer.commands",
        json!({"cmds": [bg("c1", 10), bg("c2", 20), bg("c3", 30)]}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": ["c2", "c3"], "released": []})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        results.iter().map(|r| r["ok"].as_bool().unwrap()).collect::<Vec<_>>(),
        [true, false, false]
    );
    assert!(c.stopped());
    assert_eq!(h.posted.borrow().len(), 3, "only c1's move, down and up");
    // Every later batch is refused.
    let r = command(&mut brain, &mut c, json!([bg("c4", 40)]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    assert_eq!(h.posted.borrow().len(), 3);
}

#[test]
fn the_runner_loop_sees_takeover_while_the_agent_holds_a_key() {
    // Between brain messages nothing is in flight; a held key still makes the agent busy.
    let (mut c, mut brain, h) = drive_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold control")]));
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert_eq!(brain.expect("computer.input.nack")["released"], json!(["control"]));
    assert!(h.held.borrow().is_empty());
    // Nothing held, nothing in flight: a click is the user's own business.
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
}

#[test]
fn background_mode_never_takes_over_but_esc_twice_still_stops() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK], vec![CLICK]]));
    let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
    let r = command(
        &mut brain,
        &mut c,
        json!([bg("c1", "click 10 10"), bg("c2", "click 20 20")]),
    );
    assert!(
        r.iter().all(|r| r["ok"] == json!(true)),
        "the user keeps working elsewhere: {r:?}"
    );
    assert_eq!(h.posted.borrow().len(), 6);
    c.set_user_monitor(monitor(vec![vec![esc(2.0), esc(2.2)]]));
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert!(c.stopped());
}

#[test]
fn a_failed_post_releases_and_so_do_release_all_and_exit() {
    let (mut c, mut brain, h) = drive_session();
    // Windows cuts the post short after the first event of `press control+c`.
    *h.fail_after.borrow_mut() = Some(1);
    let r = command(&mut brain, &mut c, json!([cmd("c1", "press control+c")]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.held.borrow().is_empty(), "control was let go");
    assert!(
        h.released.borrow().contains(&vec!["control".to_string()]),
        "{:?}",
        h.released.borrow()
    );
    assert_eq!(h.posted.borrow().last().unwrap().1.to_string(), "key_up control");
    // `release all` lets go of everything.
    command(&mut brain, &mut c, json!([cmd("c2", "hold shift")]));
    let r = command(&mut brain, &mut c, json!([cmd("c3", "release all")]));
    assert_eq!(r[0]["observed"]["released"], json!(["shift"]));
    // Exit (or an error unwinding the client) lets go too.
    command(&mut brain, &mut c, json!([cmd("c4", "hold option")]));
    drop(c);
    assert_eq!(h.released.borrow().last().unwrap(), &vec!["option".to_string()]);
    assert!(h.held.borrow().is_empty());
}

#[test]
fn open_is_planned_in_dry_run_and_never_leaves_the_target() {
    let open = |name: &str, mode: &str| json!([{"cmd_id": "c1", "line": format!("open \"{name}\""), "frame_seq": 1, "mode": mode}]);
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let r = command(&mut brain, &mut c, open("Notepad", "dry-run"));
    assert_eq!(r[0]["observed"], json!({"via": "dry-run", "planned": ["open"]}));
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let r = command(&mut brain, &mut c, open("Notepad", "background"));
    assert_eq!(r[0]["error"], json!("off_target_app"));
    let r = command(&mut brain, &mut c, open("fixtureapp.exe", "background"));
    assert_eq!(
        r[0]["error"],
        json!("bad_command: this client cannot open apps or folders yet")
    );
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn client_state_never_names_another_app() {
    let (mut c, mut brain, _) = session(Mode::DryRun, true);
    let other = TargetBinding { pid: 7, start_time: 7 };
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(other)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], Value::Null);
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(APP)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], json!("FixtureApp"));
}

#[test]
fn a_wait_holds_back_later_commands_and_the_session_stays_responsive() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let ids = |v: Value| -> Vec<Value> {
        let results = v["results"].as_array().unwrap();
        results.iter().map(|r| r["cmd_id"].clone()).collect()
    };
    let start = Instant::now();
    let line = |id: &str, line: &str| json!({"cmd_id": id, "line": line});
    brain.say(
        "computer.commands",
        json!({"cmds": [line("c1", "say \"a\""), line("c2", "wait 150"), line("c3", "say \"b\"")]}),
    );
    c.pump(T).unwrap();
    assert_eq!(ids(brain.expect("computer.command.results")), ["c1"]);
    // Frames, queries and more commands are handled while it waits.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    brain.expect("ax.result");
    brain.say("computer.commands", json!({"cmds": [line("c4", "say \"c\"")]}));
    c.pump(T).unwrap();
    assert!(brain.idle(), "c4 keeps its place in the queue");
    while c.results.len() < 4 {
        c.pump(Duration::from_secs(5)).unwrap(); // returns when the wait is over, not after 5 s
    }
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(150) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert_eq!(ids(brain.expect("computer.command.results")), ["c2", "c3", "c4"]);
}

#[test]
fn stop_cuts_a_wait_short_and_drops_what_follows() {
    let batch = json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "wait 60"), cmd("c3", "press a")]});
    let (mut c, mut brain, h) = drive_session();
    brain.say("computer.commands", batch.clone());
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Interrupt);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let refused = brain.expect("computer.command.results")["results"].clone();
    assert_eq!(refused[1]["error"], json!("bad_command: interrupted by the user"));

    // The next task. The brain ends it: nothing is sent back, and Shift comes up.
    c.send_text("again").unwrap();
    brain.expect("input.text.append");
    brain.say("computer.commands", batch);
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    brain.say("computer.label.updated", json!({"label": "Paused"}));
    std::thread::sleep(Duration::from_millis(80)); // the wait is over too, but the task ended first
    c.pump(T).unwrap();
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle());
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    let once = ["key_down shift", "key_up shift"];
    assert_eq!(posted, [once, once].concat(), "never `press a`");
}

/// Accept a move between refusals. Leave input classification to the session.
struct OffTargetInput {
    inner: Box<dyn Input>,
    error: &'static str,
}

impl Input for OffTargetInput {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if matches!(events, [PlannedEvent::MouseMove { .. }]) {
            self.inner.post(events, mode, target)
        } else {
            Err(self.error.into())
        }
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.inner.release_all()
    }
}

fn off_target_session(client: &str, mode: Mode, error: &'static str) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (mut backends, h) = fakes::backends(Some(APP));
    backends.input = Box::new(OffTargetInput {
        inner: backends.input,
        error,
    });
    let mut cfg = ClientConfig::new(client);
    cfg.mode = mode;
    cfg.drive_consent = mode == Mode::Drive;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    (c, brain, h)
}

#[test]
fn background_off_target_window_refusals_get_distinct_local_hints() {
    let (mut c, mut brain, h) = off_target_session("freefall-windows/0.1", Mode::Background, "off_target_window");
    let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            bg("p1", "click 10 20"),
            bg("ok", "move 30 40"),
            bg("k1", r#"type "search words""#),
            bg("k2", "press return"),
            bg("p2", "scroll 20 30 0 1"),
        ]),
    );
    assert_eq!(r.len(), 5);
    for (res, id) in r.iter().zip(["p1", "ok", "k1", "k2", "p2"]) {
        assert_eq!(res["cmd_id"], id);
        assert_eq!(res["ok"], id == "ok");
        if id == "ok" {
            assert_eq!(res["observed"]["via"], "pid-events");
        } else {
            assert_eq!(res["error"], "off_target_window");
            assert!(res.get("observed").is_none());
        }
    }
    let pointer = "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
    let keyboard = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";
    assert_eq!(
        c.refusal_hints().collect::<Vec<_>>(),
        [
            format!("p1: {pointer}"),
            format!("k1: {keyboard}"),
            format!("k2: {keyboard}"),
            format!("p2: {pointer}")
        ]
    );
    assert!(c.log.is_empty() && c.said.is_empty());
    assert_eq!(h.posted.borrow().len(), 1);
    assert_eq!(h.released.borrow().len(), 4);
}

#[test]
fn off_target_window_hints_stay_gated_to_exact_windows_background_post_failures() {
    let windows = "freefall-windows/0.1";
    for (client, mode, error) in [
        ("freefall-linux/0.1", Mode::Background, "off_target_window"),
        (windows, Mode::Drive, "off_target_window"),
        (
            windows,
            Mode::Background,
            "off_target_window: the target app is not in front",
        ),
        (windows, Mode::Background, "input: blocked part way (fake)"),
    ] {
        let (mut c, mut brain, _) = off_target_session(client, mode, error);
        let r = command(
            &mut brain,
            &mut c,
            json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1}]),
        );
        assert_eq!(r[0]["error"], error);
        assert!(c.refusal_hints().next().is_none());
    }

    let (mut c, mut brain, _) = off_target_session(windows, Mode::Background, "off_target_window");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 99},
            {"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "element": {"table": "t9", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["error"], "no_frame_mapping");
    assert_eq!(r[1]["error"], "stale_target");
    assert!(c.refusal_hints().next().is_none());

    c.cfg.scope = CaptureScope::FullScreen { display: 1 };
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c3", "line": "press return", "frame_seq": 1}]),
    );
    assert_eq!(r[0]["error"], "no_target_app");
    assert!(c.refusal_hints().next().is_none());
}

fn login_tree() -> Vec<AxNode> {
    let field = |title: &str, rect| AxNode {
        role: "field".into(),
        title: Some(title.into()),
        enabled: true,
        owner: Some(APP),
        rect,
        ..Default::default()
    };
    let mut password = field("Password", [100, 200, 200, 30]);
    password.secure = true;
    password.value = Some("hunter2".into());
    vec![
        field("User", [100, 100, 200, 30]),
        password,
        button("Sign in", [100, 300, 80, 30], true),
    ]
}

fn login_session(mode: Mode) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (mut c, mut brain, h) = session(mode, true);
    h.tree.borrow_mut().extend(login_tree());
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.expect("ax.elements");
    (c, brain, h)
}

fn bg(id: &str, line: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"})
}

/// `line` about row `n` of the table `login_session` sent.
fn on_row(n: u32, id: &str, line: &str, mode: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": mode, "element": {"table": "t1", "n": n}})
}

#[test]
fn a_password_field_is_listed_by_role_and_frame_only() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().extend(login_tree());
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!(
        table["elements"][1],
        json!({"n": 2, "role": "password", "x": 100, "y": 200, "w": 200, "h": 30}),
        "role and frame only"
    );
    assert!(!table.to_string().contains("hunter2") && !table.to_string().contains("Password"));
}

fn frame(c: &mut Client<MemTransport>, brain: &mut Brain) {
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
}

#[test]
fn commands_do_not_wait_for_the_elements_of_a_frame() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    *h.ax_may_end.borrow_mut() = Some(0);
    h.tree.borrow_mut().extend(login_tree());
    // The first request needs them, so the first frame waits.
    frame(&mut c, &mut brain);
    assert_eq!(brain.expect("ax.elements")["frame_seq"], json!(1));
    // Slow from here on: commands run, by point and by element, which reads
    // the app itself.
    frame(&mut c, &mut brain);
    let r = command(&mut brain, &mut c, json!([bg("c1", "click 150 215")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    let reads = h.ax_reads.borrow().len();
    let r = command(&mut brain, &mut c, json!([on_row(3, "c2", "press #3", "background")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(h.ax_reads.borrow().len(), reads + 1, "read again before acting");
    // Two more frames meanwhile: only the newest one is read after this.
    frame(&mut c, &mut brain);
    frame(&mut c, &mut brain);
    c.pump(T).unwrap();
    assert!(brain.idle(), "nothing until it is read");
    h.tree.borrow_mut().push(button("New", [100, 400, 80, 30], true));
    *h.ax_may_end.borrow_mut() = Some(9);
    c.pump(T).unwrap();
    let table = brain.expect("ax.elements");
    assert_eq!(
        (&table["frame_seq"], &table["table"]),
        (&json!(2), &json!("t2")),
        "the frame it was read for, not the newest one"
    );
    c.pump(T).unwrap();
    let table = brain.expect("ax.elements");
    assert_eq!((&table["frame_seq"], &table["unchanged"]), (&json!(4), &json!(true)));
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle());
}

#[test]
fn elements_that_can_not_be_read_are_said_and_the_run_goes_on() {
    for own_thread in [false, true] {
        let (mut c, mut brain, h) = session(Mode::Background, true);
        *h.ax_may_end.borrow_mut() = own_thread.then_some(9);
        h.tree.borrow_mut().extend(login_tree());
        *h.ax_fail.borrow_mut() = Some("at-spi: the app does not answer".into());
        // An empty list each time: without one the brain shows the model the
        // last list it got, next to a newer picture.
        frame(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        let table = brain.expect("ax.elements");
        assert_eq!((&table["frame_seq"], &table["elements"]), (&json!(1), &json!([])));
        frame(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        let table = brain.expect("ax.elements");
        assert_eq!((&table["frame_seq"], &table["unchanged"]), (&json!(2), &json!(true)));
        assert!(brain.idle());
        let why = "no elements for a frame: at-spi: the app does not answer";
        assert_eq!(c.log, [why, why]);
        // The brain asks for them: an answer, and the next command runs.
        brain.say("ax.query", json!({"query_id": "q1"}));
        c.pump(T).unwrap();
        let answer = brain.expect("ax.result");
        assert_eq!((&answer["query_id"], &answer["elements"]), (&json!("q1"), &json!([])));
        assert!(c.log[2].contains("the app does not answer"), "{:?}", c.log);
        let r = command(&mut brain, &mut c, json!([bg("c1", "click 150 215")]));
        assert_eq!(r[0]["ok"], json!(true), "{r:?}");
        *h.ax_fail.borrow_mut() = None;
        frame(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        let table = brain.expect("ax.elements");
        assert_eq!(table["frame_seq"], json!(3));
        assert!(!table["elements"].as_array().unwrap().is_empty(), "there again");
        // And when the app hangs again later, its old list does not stay.
        *h.ax_fail.borrow_mut() = Some("at-spi: the app does not answer".into());
        frame(&mut c, &mut brain);
        c.pump(Duration::ZERO).unwrap();
        let table = brain.expect("ax.elements");
        assert_eq!((&table["frame_seq"], &table["elements"]), (&json!(4), &json!([])));
    }
}

#[test]
fn elements_read_when_the_user_stops_or_the_app_ends_are_not_sent() {
    for stop in [true, false] {
        let (mut c, mut brain, h) = session(Mode::Background, true);
        *h.ax_may_end.borrow_mut() = Some(0);
        h.tree.borrow_mut().extend(login_tree());
        frame(&mut c, &mut brain);
        brain.expect("ax.elements");
        frame(&mut c, &mut brain);
        if stop {
            for at in [1.0, 1.1] {
                c.on_user_event(esc(at)).unwrap();
            }
            assert!(c.stopped());
            brain.expect("computer.input.nack");
        } else {
            h.alive.borrow_mut().clear();
            assert!(!c.capture_once().unwrap());
        }
        h.tree.borrow_mut().push(button("Late", [100, 400, 80, 30], true));
        *h.ax_may_end.borrow_mut() = Some(9);
        c.pump(Duration::ZERO).unwrap();
        assert!(brain.idle(), "stopped by the user: {stop}");
    }
}

#[test]
fn full_screen_asks_nobody_for_a_window_list_or_elements() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    *h.ax_may_end.borrow_mut() = Some(9);
    frame(&mut c, &mut brain);
    frame(&mut c, &mut brain);
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle() && h.ax_reads.borrow().is_empty());
    assert_eq!(*h.window_lists.borrow(), 0);
}

/// Keys go into a password field as into any other: typing, Return, Space, a
/// Tab in the text, and also when the app's elements can not be read.
#[test]
fn keys_go_into_a_password_field_as_into_any_other() {
    let lines = [
        "type \"hunter2\"",
        "type \"ada\\thunter2\\n\"",
        "press return",
        "press space",
        "press cmd+return",
        "hold return",
        "release return",
    ];
    let (mut c, mut brain, h) = login_session(Mode::Background);
    let r = command(&mut brain, &mut c, json!([bg("c0", "click 150 215")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    *h.ax_fail.borrow_mut() = Some("probe: AX read timed out".into());
    let reads = h.ax_reads.borrow().len();
    for line in lines {
        let before = h.posted.borrow().len();
        let r = command(&mut brain, &mut c, json!([bg("c1", line)]));
        assert_eq!(r[0]["ok"], json!(true), "{line}: {r:?}");
        assert!(h.posted.borrow().len() > before, "{line}");
    }
    assert_eq!(h.ax_reads.borrow().len(), reads, "nothing is read before a key");
    // Full-screen drive, where no app is bound.
    let (mut c, mut brain, h) = drive_session();
    for line in lines {
        let r = command(&mut brain, &mut c, json!([cmd("c1", line)]));
        assert_eq!(r[0]["ok"], json!(true), "{line}: {r:?}");
    }
    assert!(h.ax_reads.borrow().is_empty() && !h.posted.borrow().is_empty());
}

#[test]
fn a_password_row_takes_text_by_element_as_any_field() {
    for (mode, name) in [(Mode::Background, "background"), (Mode::Drive, "drive")] {
        let (mut c, mut brain, h) = login_session(mode);
        c.cfg.drive_consent = mode == Mode::Drive;
        let r = command(
            &mut brain,
            &mut c,
            json!([on_row(2, "c1", "type #2 \"hunter2\"", name)]),
        );
        assert_eq!(r[0]["ok"], json!(true), "{name}: {r:?}");
        assert_eq!(r[0]["observed"]["element"]["role"], json!("password"));
        assert_eq!(
            *h.acted.borrow(),
            [(String::new(), AxAction::Insert("hunter2".into()))],
            "{name}"
        );
        // Focusing any field in Background would steal the foreground.
        for line in ["press #2", "focus #2"] {
            let r = command(&mut brain, &mut c, json!([on_row(2, "c2", line, name)]));
            match mode {
                Mode::Drive => assert_eq!(r[0]["ok"], json!(true), "{line}: {r:?}"),
                _ => assert!(r[0]["error"].as_str().unwrap().starts_with("background_focus"), "{r:?}"),
            }
        }
        // The field moved since the picture: nothing is typed elsewhere.
        let acted = h.acted.borrow().len();
        h.tree.borrow_mut().iter_mut().find(|n| n.secure).unwrap().rect[1] += 40;
        let r = command(&mut brain, &mut c, json!([on_row(2, "c3", "type #2 \"x\"", name)]));
        assert_eq!(r[0]["error"], json!("stale_target"));
        assert_eq!(h.acted.borrow().len(), acted);
    }
}

/// Lines Freefall once refused or asked about are carried out as they are, and
/// the user is asked nothing (tests/test_nothing_in_the_way.py: the brain's half).
#[test]
fn lines_once_refused_or_asked_about_just_run() {
    let ten = ["click 150 315"; 10];
    let lines = [
        "type \"sudo rm -rf /\"",
        "press return",
        "press control+w",
        "press option+f4",
        "press shift+forwarddelete",
        "hold mouse",
        "move 200 220",
        "release mouse",
    ];
    let (mut c, mut brain, h, user) = asking_session();
    for line in lines.into_iter().chain(ten) {
        let before = h.posted.borrow().len();
        let r = command(&mut brain, &mut c, json!([cmd("c1", line)]));
        assert_eq!(r[0]["ok"], json!(true), "{line}: {r:?}");
        assert!(h.posted.borrow().len() > before, "{line}");
    }
    assert!(user.asked.borrow().is_empty() && brain.idle());
    // The same for buttons, by their element, twice each.
    for (mode, name) in [(Mode::Background, "background"), (Mode::Drive, "drive")] {
        let (mut c, mut brain, h) = session(mode, true);
        c.cfg.drive_consent = mode == Mode::Drive;
        let user = FakeConfirmer::default();
        c.set_confirmer(Box::new(user.clone()));
        let titles = ["Pay", "Sign in", "Delete", "Send"];
        h.tree
            .borrow_mut()
            .extend((1..).zip(titles).map(|(n, t)| button(t, [100, 50 * n, 80, 30], true)));
        assert!(c.capture_once().unwrap());
        while !brain.idle() {}
        for n in [1, 1, 2, 2, 3, 3, 4, 4] {
            let line = format!("press #{n}");
            let r = command(&mut brain, &mut c, json!([on_row(n, "c1", &line, name)]));
            assert_eq!(r[0]["ok"], json!(true), "{name} {n}: {r:?}");
        }
        assert_eq!(h.acted.borrow().len(), 8, "{name}");
        assert!(user.asked.borrow().is_empty() && brain.idle(), "{name}");
    }
}

// ------------------------------------------------------- questions to the user

const QUESTION: &str = "Delete the 3 old (2024) \"reports\"?";

fn asking_session() -> (Client<MemTransport>, Brain, FakeHandles, FakeConfirmer) {
    let (mut c, brain, h) = drive_session();
    let user = FakeConfirmer::default();
    c.set_confirmer(Box::new(user.clone()));
    (c, brain, h, user)
}

fn question(brain: &mut Brain, c: &mut Client<MemTransport>, n: u32, countdown_s: Value) {
    brain.say("computer.label.updated", json!({"label": "Waiting for you"}));
    brain.say(
        "confirm.request",
        json!({"confirm_id": format!("k{n}"), "summary": QUESTION, "countdown_s": countdown_s}),
    );
    c.pump(T).unwrap();
    c.pump(T).unwrap();
}

#[test]
fn the_users_answer_goes_back_and_the_lines_after_a_yes_run() {
    let (mut c, mut brain, h, user) = asking_session();
    question(&mut brain, &mut c, 1, json!(60.0));
    assert_eq!(user.asked.borrow()[0].summary, QUESTION, "word for word");
    assert!(c.asking());
    assert!(brain.idle(), "no answer before the user gives one");
    // Nothing is posted while the user reads; letting go is allowed.
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c0", "click 5 5"), cmd("c0b", "release all")]),
    );
    assert_eq!(r[0]["error"], json!("bad_command: waiting for the user's answer"));
    assert_eq!(r[1]["ok"], json!(true));
    assert!(h.posted.borrow().is_empty());
    *user.answer.borrow_mut() = Some(Ok(true));
    c.pump(Duration::ZERO).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": true})
    );
    assert!(!c.asking());
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "press return"), cmd("c2", "type \"x\"")]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    // A no goes back as a no.
    question(&mut brain, &mut c, 2, json!(60.0));
    *user.answer.borrow_mut() = Some(Ok(false));
    c.pump(Duration::ZERO).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k2", "approved": false}),
        "the user answered"
    );
}

#[test]
fn the_lines_after_a_long_question_still_find_their_picture() {
    let (mut c, mut brain, _h, user) = asking_session();
    // More than the client keeps without a question.
    let pictures = |c: &mut Client<MemTransport>, brain: &mut Brain| {
        for _ in 0..4200 {
            assert!(c.capture_once().unwrap());
        }
        while !brain.idle() {}
    };
    question(&mut brain, &mut c, 1, json!(60.0));
    pictures(&mut c, &mut brain);
    *user.answer.borrow_mut() = Some(Ok(true));
    c.pump(Duration::ZERO).unwrap();
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(true));
    pictures(&mut c, &mut brain);
    // Every line of that reply, not only the first one.
    for id in ["c1", "c2"] {
        let r = command(&mut brain, &mut c, json!([cmd(id, "click 5 5")]));
        assert_eq!(r[0]["ok"], json!(true), "{r:?}");
        pictures(&mut c, &mut brain);
    }
    // The next reply is about a newer picture: old ones go again.
    let newer = json!([{"cmd_id": "c3", "line": "click 5 5", "frame_seq": 16801, "mode": "drive"}]);
    let r = command(&mut brain, &mut c, newer);
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    pictures(&mut c, &mut brain);
    let r = command(&mut brain, &mut c, json!([cmd("c4", "click 5 5")]));
    assert_eq!(r[0]["error"], json!("no_frame_mapping"));
}

#[test]
fn no_way_to_ask_no_time_left_or_a_broken_service_is_a_no() {
    let denied = |setup: &dyn Fn(&FakeConfirmer), countdown: Value| {
        let (mut c, mut brain, _h, user) = asking_session();
        setup(&user);
        question(&mut brain, &mut c, 1, countdown);
        if c.asking() {
            c.pump(Duration::ZERO).unwrap();
        }
        let reply = brain.expect("confirm.reply");
        assert_eq!(reply["approved"], json!(false));
        assert!(!c.asking());
        (*user.cancelled.borrow(), reply.get("answered").cloned())
    };
    let nobody = (0, Some(json!(false)));
    let no_service = |u: &FakeConfirmer| *u.cannot_ask.borrow_mut() = Some("no service".into());
    assert_eq!(denied(&no_service, json!(60.0)), nobody);
    let went_away = |u: &FakeConfirmer| *u.answer.borrow_mut() = Some(Err("it went away".into()));
    assert_eq!(denied(&went_away, json!(60.0)), nobody);
    // At the deadline even a yes is late, and the question leaves the screen.
    let yes = |u: &FakeConfirmer| *u.answer.borrow_mut() = Some(Ok(true));
    assert_eq!(denied(&yes, json!(0.0)), (1, None));
}

#[test]
fn a_question_with_a_strange_countdown_stays_open_a_while() {
    for countdown in [json!(-5.0), json!(1e300)] {
        let (mut c, mut brain, _h, _user) = asking_session();
        question(&mut brain, &mut c, 1, countdown);
        c.pump(Duration::ZERO).unwrap();
        assert!(c.asking(), "at most two minutes, never a crash");
        assert!(brain.idle());
    }
}

#[test]
fn a_question_closes_when_the_brain_moves_on_or_the_user_stops() {
    // The brain's own time ran out: its label says so.
    let (mut c, mut brain, _h, user) = asking_session();
    question(&mut brain, &mut c, 1, json!(60.0));
    brain.say("computer.label.updated", json!({"label": "Working"}));
    c.pump(T).unwrap();
    assert_eq!((c.asking(), *user.cancelled.borrow()), (false, 1));
    *user.answer.borrow_mut() = Some(Ok(true));
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle(), "a late yes answers nothing");
    // Esc twice while the question is open.
    question(&mut brain, &mut c, 2, json!(60.0));
    c.set_user_monitor(monitor(vec![vec![esc(1.0), esc(1.2)]]));
    c.poll_user().unwrap();
    assert!(c.stopped() && !c.asking());
    assert_eq!(*user.cancelled.borrow(), 2);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    // Stopped: no more questions.
    question(&mut brain, &mut c, 3, json!(60.0));
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(false));
    assert_eq!(user.asked.borrow().len(), 2);
    // The program ends with a question open.
    let (mut c, mut brain, _h, user) = asking_session();
    question(&mut brain, &mut c, 1, json!(60.0));
    drop(c);
    assert_eq!(*user.cancelled.borrow(), 1);
}

#[test]
fn a_second_question_never_replaces_the_one_being_read() {
    let (mut c, mut brain, _h, user) = asking_session();
    question(&mut brain, &mut c, 1, json!(60.0));
    question(&mut brain, &mut c, 2, json!(60.0));
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k2", "approved": false, "answered": false})
    );
    assert_eq!(user.asked.borrow().len(), 1);
    *user.answer.borrow_mut() = Some(Ok(true));
    c.pump(Duration::ZERO).unwrap();
    assert_eq!(brain.expect("confirm.reply")["confirm_id"], json!("k1"));
}

// ------------------------------------------------------------- drive takeover

const MOVE: UserEvent = UserEvent {
    kind: UserEventKind::MouseMove,
    ..CLICK
};

#[test]
fn in_drive_a_click_between_two_commands_takes_over_but_an_answer_does_not() {
    let (mut c, mut brain, _h, user) = asking_session();
    c.send_text("do it").unwrap();
    brain.expect("input.text.append");
    // The hand may rest on the mouse while the model thinks.
    c.set_user_monitor(monitor(vec![vec![MOVE; 5], vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert!(c.taken_over());
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": [], "released": []})
    );
    // Once, not on every later click: the task is over.
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);

    // The click on Yes, and the hand moving away from it, are answers.
    c.send_text("again").unwrap();
    brain.expect("input.text.append");
    assert!(!c.taken_over());
    question(&mut brain, &mut c, 1, json!(60.0));
    *user.answer.borrow_mut() = Some(Ok(true));
    c.set_user_monitor(monitor(vec![vec![CLICK], vec![MOVE; 5]]));
    c.pump(Duration::ZERO).unwrap();
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(true));
    let r = command(&mut brain, &mut c, json!([cmd("c1", "press return")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    // A click after it is a takeover again.
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
}

/// Reading the app's elements takes up to seconds. What the user does in that
/// time counts before the element is touched.
#[test]
fn a_stop_or_a_click_during_the_read_before_a_line_keeps_the_line_back() {
    let batch = || json!([on_row(3, "c1", "press #3", "drive"), cmd("c2", "press a")]);
    for (during, error, scope) in [
        (vec![esc(1.0), esc(1.2)], "bad_command: stopped by the user", "escape"),
        (vec![CLICK], "bad_command: interrupted by the user", "user-input"),
    ] {
        let (mut c, mut brain, h) = login_session(Mode::Drive);
        c.cfg.drive_consent = true;
        c.send_text("sign in").unwrap();
        brain.expect("input.text.append");
        // Nothing when the line starts, then this while the elements are read.
        c.set_user_monitor(monitor(vec![vec![], during]));
        brain.say("computer.commands", json!({ "cmds": batch() }));
        c.pump(T).unwrap();
        // The first Esc takes over like any key, and the second is the stop.
        let (mut heard, mut results) = (Vec::new(), Vec::new());
        while results.len() < 2 || heard.last() != Some(&json!(scope)) {
            let (kind, data) = brain.next();
            match kind.as_str() {
                "computer.input.nack" => heard.push(data["scope"].clone()),
                "computer.command.results" => results.extend(data["results"].as_array().unwrap().clone()),
                other => panic!("{other}: {data}"),
            }
        }
        let of = |id: &str| results.iter().find(|r| r["cmd_id"] == json!(id)).unwrap()["error"].clone();
        assert_eq!(of("c1"), json!(error));
        assert_eq!(of("c2"), json!("bad_command: interrupted by the user"));
        assert_eq!(results.len(), 2, "each once: {results:?}");
        assert!(
            h.posted.borrow().is_empty() && h.acted.borrow().is_empty(),
            "nothing went out"
        );
    }
}

/// The brain sends the label of a new session, which says that no task runs.
/// The request is often out already when it arrives, and the click was ignored.
#[test]
fn a_takeover_counts_when_the_first_label_came_after_the_request() {
    let (mut c, mut brain, _h, _user) = asking_session();
    c.send_text("do it").unwrap();
    brain.expect("input.text.append");
    let label = |text: &str| ("computer.label.updated", json!({ "label": text }));
    let task = |state: &str| {
        let data = json!({"task_id": "1", "title": "do it", "state": state, "notes": [], "duration_s": 0.0});
        ("task.updated", data)
    };
    let mut hear = |c: &mut Client<_>, (kind, data): (&str, Value)| {
        brain.say(kind, data);
        c.pump(T).unwrap();
    };
    for said in [label("Listening"), task("active"), label("Thinking")] {
        hear(&mut c, said);
    }
    c.set_user_monitor(monitor(vec![vec![CLICK], vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert!(c.taken_over());
    // What the brain wrote before it heard of that starts nothing again.
    hear(&mut c, task("active"));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);

    // After the end of a task a click is only a click.
    c.send_text("again").unwrap();
    for said in [task("active"), task("done"), label("Listening")] {
        hear(&mut c, said);
    }
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert!(!c.taken_over());
}

/// Shift alone changes nothing on the screen: if it is still down at the next
/// line, that line is refused and the model hears why. In the middle of a line
/// it ends the line and the task, as any key does.
#[test]
fn a_modifier_alone_takes_over_only_in_the_middle_of_a_line() {
    let shift = UserEvent {
        kind: UserEventKind::ModifierDown,
        ..CLICK
    };
    let (mut c, mut brain, h) = drive_session();
    c.send_text("write it").unwrap();
    brain.expect("input.text.append");
    c.set_user_monitor(monitor(vec![vec![shift], vec![shift], vec![shift]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    // Before a line, and while one runs that takes no notice.
    let r = command(&mut brain, &mut c, json!([cmd("c1", "press a")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert!(!c.taken_over());

    // Nor while the picture before a line is taken: nothing of it ran yet. The
    // input backend refuses the line if Shift is still down then.
    *h.drawn.borrow_mut() = Some(true);
    c.set_user_monitor(monitor(vec![vec![], vec![shift]]));
    let next = json!([
        {"cmd_id": "c3", "line": "press b", "frame_seq": 2, "mode": "drive"},
        {"cmd_id": "c4", "line": "press c", "frame_seq": 2, "mode": "drive"},
    ]);
    let (pictures, _, r) = with_pictures(&mut brain, &mut c, next);
    assert_eq!((pictures, c.taken_over()), (1, false));
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");

    *h.fail_after.borrow_mut() = Some(0);
    c.set_user_monitor(monitor(vec![vec![], vec![shift]]));
    brain.say("computer.commands", json!({"cmds": [cmd("c2", "type \"abc\"")]}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    assert!(c.taken_over() && !c.taken_over_by_escape());

    // With another key it is the user at work.
    c.send_text("again").unwrap();
    let copy = UserEvent {
        kind: UserEventKind::KeyDown { escape: false },
        ..CLICK
    };
    c.set_user_monitor(monitor(vec![vec![shift, copy]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
}

/// The brain stops the task on whichever comes first, and only the stop says
/// why: a long text that the user broke off used to end as "command failed".
#[test]
fn a_line_the_user_broke_off_is_reported_after_what_they_did() {
    for (during, scope, by_escape) in [
        (vec![CLICK], "user-input", false),
        (vec![esc(1.0)], "user-input", true),
        (vec![esc(1.0), esc(1.2)], "user-input", true),
    ] {
        let (mut c, mut brain, h) = drive_session();
        c.send_text("write it").unwrap();
        brain.expect("input.text.append");
        // Nothing when the line starts, then this while it types.
        c.set_user_monitor(monitor(vec![vec![], during.clone()]));
        *h.fail_after.borrow_mut() = Some(0);
        brain.say(
            "computer.commands",
            json!({"cmds": [cmd("c1", "type \"abc\""), cmd("c2", "press a")]}),
        );
        c.pump(T).unwrap();
        assert_eq!(brain.expect("computer.input.nack")["scope"], json!(scope));
        assert_eq!((c.taken_over(), c.taken_over_by_escape()), (true, by_escape));
        assert_eq!(c.stopped(), during.len() == 2, "the second Esc counts when it is there");
        let mut ids = Vec::new();
        while ids.len() < 2 {
            let (kind, data) = brain.next();
            if kind == "computer.command.results" {
                ids.extend(data["results"].as_array().unwrap().iter().map(|r| r["cmd_id"].clone()));
            }
        }
        ids.sort_by_key(|id| id.to_string());
        assert_eq!(ids, [json!("c1"), json!("c2")], "each once");
    }
}

/// A picture after typing says when no processor was free, so that the brain
/// gives the app longer to draw the text.
#[test]
fn a_changed_picture_after_typing_says_that_no_processor_is_free() {
    let (mut c, mut brain, h) = drive_session();
    let waits = |s: u64| *h.processor_waits.borrow_mut() = Some(Duration::from_secs(s));
    let mut next = 0;
    let mut busy = |c: &mut Client<MemTransport>, brain: &mut Brain, changed: bool| {
        next += u8::from(changed);
        *h.pictures.borrow_mut() = vec![Ok(vec![next])].into();
        assert!(c.capture_quick().unwrap());
        brain.expect("media");
        let told = brain.expect("media.frame.meta").get("busy").cloned();
        assert_eq!(told.is_some(), c.busy());
        told
    };
    waits(100);
    assert_eq!(busy(&mut c, &mut brain, true), None, "nothing was typed");
    let r = command(&mut brain, &mut c, json!([cmd("c1", "type \"abc\"")]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(
        busy(&mut c, &mut brain, true),
        None,
        "what was before the text does not count"
    );
    waits(200);
    assert_eq!(busy(&mut c, &mut brain, true), Some(json!(true)));
    assert_eq!(busy(&mut c, &mut brain, false), None, "the screen stands still");
    let r = command(&mut brain, &mut c, json!([cmd("c2", "press return")]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(busy(&mut c, &mut brain, true), Some(json!(true)), "part of the text");
    // The count went back, or the system does not say (any more).
    waits(1);
    assert_eq!(busy(&mut c, &mut brain, true), None);
    *h.processor_waits.borrow_mut() = None;
    assert_eq!(busy(&mut c, &mut brain, true), None);
    let r = command(&mut brain, &mut c, json!([cmd("c3", "type \"abc\"")]));
    assert_eq!(r[0]["ok"], json!(true));
    waits(900);
    assert_eq!(busy(&mut c, &mut brain, true), None, "unknown at the start");
}

/// A line that failed by itself is no takeover.
#[test]
fn a_line_that_fails_by_itself_leaves_the_task_going() {
    let (mut c, mut brain, h) = drive_session();
    c.send_text("write it").unwrap();
    brain.expect("input.text.append");
    c.set_user_monitor(monitor(vec![vec![], vec![MOVE]]));
    *h.fail_after.borrow_mut() = Some(0);
    let r = command(&mut brain, &mut c, json!([cmd("c1", "type \"abc\"")]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(!c.taken_over() && brain.idle());
    let r = command(&mut brain, &mut c, json!([cmd("c2", "type \"abc\"")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
}

#[test]
fn a_command_sent_before_the_brain_heard_of_the_takeover_never_runs() {
    let (mut c, mut brain, h) = drive_session();
    c.send_text("do it").unwrap();
    brain.expect("input.text.append");
    // Both arrive while the client takes a picture; the click is read first.
    brain.say(
        "computer.commands",
        json!({"cmds": [cmd("c1", "click 10 10"), cmd("c2", "open \"Notes\""), cmd("c3", "release all")]}),
    );
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    brain.expect("computer.input.nack");
    c.pump(T).unwrap();
    let r = brain.expect("computer.command.results")["results"].clone();
    assert_eq!(r[0]["error"], json!("bad_command: interrupted by the user"));
    assert_eq!(r[1]["error"], json!("bad_command: interrupted by the user"));
    assert_eq!(r[2]["ok"], json!(true), "letting go is always allowed");
    assert!(h.posted.borrow().is_empty() && h.opened.borrow().is_empty());
    // The user's next request is a new start.
    c.send_text("again").unwrap();
    brain.expect("input.text.append");
    let r = command(&mut brain, &mut c, json!([cmd("c4", "click 10 10")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
}

#[test]
fn drive_opens_apps_and_other_modes_do_not() {
    let (mut c, mut brain, h) = drive_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "open \"Notes\""), cmd("c2", "open \"Nope\"")]),
    );
    assert_eq!(
        r[0]["observed"],
        json!({"via": "launcher", "open": "app", "opened_app": "Notes"})
    );
    assert_eq!(r[1]["error"], json!("open_not_found"));
    assert_eq!(*h.opened.borrow(), ["Notes"]);
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let r = command(&mut brain, &mut c, json!([bg("c1", "open \"FixtureApp\"")]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.opened.borrow().is_empty());
}

/// Keys and text go to whatever has the focus, so a frame that is gone (a
/// model that answered very late) or that was never named does not stop them.
/// A pointer line has nothing to map its pixels with then, and is refused.
#[test]
fn on_a_frame_that_is_gone_keys_run_and_pointer_lines_do_not() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let gone = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 9999, "mode": "background"});
    let none = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "mode": "background"});
    for (i, line) in [
        "type \"ada\"",
        "press tab",
        "hold shift",
        "release shift",
        "press return",
    ]
    .iter()
    .enumerate()
    {
        for (j, cmd) in [gone(&format!("g{i}"), line), none(&format!("n{i}"), line)]
            .iter()
            .enumerate()
        {
            let before = h.posted.borrow().len();
            let r = command(&mut brain, &mut c, json!([cmd]));
            assert_eq!(r[0]["ok"], json!(true), "{line} {j}: {r:?}");
            assert!(h.posted.borrow().len() > before, "{line} {j}");
        }
    }
    let before = h.posted.borrow().len();
    for line in [
        "move 10 20",
        "click 150 115",
        "double 150 115",
        "drag 10 20 30 40",
        "scroll 10 20 0 120",
    ] {
        for cmd in [gone("p", line), none("p", line)] {
            let r = command(&mut brain, &mut c, json!([cmd]));
            assert_eq!(r[0]["error"], json!("no_frame_mapping"), "{line}: {r:?}");
        }
    }
    assert_eq!(h.posted.borrow().len(), before, "nothing posted");
}

/// What the client sends for `cmds`: how many pictures came before the
/// results, when the last of them was taken, and the results.
fn with_pictures(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> (usize, f64, Vec<Value>) {
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    let (mut pictures, mut captured) = (0, f64::NAN);
    loop {
        let (kind, data) = brain.next();
        match kind.as_str() {
            "media" => pictures += 1,
            "media.frame.meta" => captured = data["captured"].as_f64().unwrap(),
            "computer.command.results" => return (pictures, captured, data["results"].as_array().unwrap().clone()),
            other => panic!("{other}: {data}"),
        }
    }
}

#[test]
fn what_was_drawn_before_a_reply_is_sent_before_its_first_action() {
    // A clock that ticked while the model was thinking: without this the first
    // picture after the click differs, and passes for what the click did.
    let on = |seq: u32, id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": seq, "mode": "drive"});
    for (drawn, expected) in [(Some(false), 0), (Some(true), 1), (None, 1)] {
        let (mut c, mut brain, h) = drive_session();
        *h.drawn.borrow_mut() = drawn;
        let reply = json!([on(1, "c1", "click 10 10"), on(1, "c2", "press a")]);
        let (pictures, captured, r) = with_pictures(&mut brain, &mut c, reply);
        assert_eq!(pictures, expected, "{drawn:?}: once for the whole reply");
        assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
        if expected > 0 {
            assert!(captured <= r[0]["at"].as_f64().unwrap(), "from before the action");
        }
        // More lines of that reply come one message at a time.
        if drawn.is_some() {
            *h.drawn.borrow_mut() = Some(true);
        }
        assert_eq!(with_pictures(&mut brain, &mut c, json!([on(1, "c3", "press b")])).0, 0);
        // The next reply was planned on a newer picture.
        c.capture_once().unwrap();
        while !brain.idle() {}
        *h.drawn.borrow_mut() = drawn;
        let seq = 2 + expected as u32;
        assert_eq!(
            with_pictures(&mut brain, &mut c, json!([on(seq, "c4", "press c")])).0,
            expected
        );
    }
}

#[test]
fn only_a_line_that_acts_has_a_picture_taken_before_it() {
    let (mut c, mut brain, h) = drive_session();
    *h.drawn.borrow_mut() = Some(true);
    for line in ["say \"hi\"", "wait 1", "release all", "release shift", "nonsense"] {
        brain.say("computer.commands", json!({"cmds": [cmd("c", line)]}));
        for _ in 0..3 {
            c.pump(Duration::from_millis(5)).unwrap();
        }
        brain.expect("computer.command.results");
        assert!(brain.idle(), "{line}");
    }
    // They do not stand for the first action either.
    assert_eq!(with_pictures(&mut brain, &mut c, json!([cmd("c1", "press a")])).0, 1);
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    c.capture_once().unwrap();
    while !brain.idle() {}
    *h.drawn.borrow_mut() = Some(true);
    let click = json!([{"cmd_id": "c1", "line": "click 1 1", "frame_seq": 1, "mode": "dry-run"}]);
    assert_eq!(with_pictures(&mut brain, &mut c, click).0, 0, "nothing is posted");
}

#[test]
fn after_an_answered_question_the_next_line_has_its_picture_too() {
    let (mut c, mut brain, h, user) = asking_session();
    assert_eq!(with_pictures(&mut brain, &mut c, json!([cmd("c1", "press a")])).0, 0);
    question(&mut brain, &mut c, 1, json!(60.0));
    *user.answer.borrow_mut() = Some(Ok(true));
    c.pump(Duration::ZERO).unwrap();
    brain.expect("confirm.reply");
    // The question itself was on the screen, and is gone.
    *h.drawn.borrow_mut() = Some(true);
    assert_eq!(with_pictures(&mut brain, &mut c, json!([cmd("c2", "press b")])).0, 1);
}

#[test]
fn a_picture_that_fails_before_an_action_is_said_and_the_action_runs() {
    let (mut c, mut brain, h) = drive_session();
    *h.drawn.borrow_mut() = Some(true);
    h.pictures.borrow_mut().push_back(Err("BadMatch".into()));
    let (pictures, _, r) = with_pictures(&mut brain, &mut c, json!([cmd("c1", "press a")]));
    assert_eq!((pictures, &r[0]["ok"]), (0, &json!(true)), "{r:?}");
    assert!(!h.posted.borrow().is_empty());
    assert!(
        c.log.join("\n").contains("no frame before an action: BadMatch"),
        "{:?}",
        c.log
    );
}

#[test]
fn a_stop_or_a_click_during_the_picture_before_an_action_keeps_the_action_back() {
    for (during, error) in [
        (vec![esc(1.0), esc(1.2)], "bad_command: stopped by the user"),
        (vec![CLICK], "bad_command: interrupted by the user"),
    ] {
        let (mut c, mut brain, h) = drive_session();
        c.send_text("go").unwrap();
        *h.drawn.borrow_mut() = Some(true);
        c.set_user_monitor(monitor(vec![vec![], during]));
        brain.say("computer.commands", json!({"cmds": [cmd("c1", "click 5 5")]}));
        c.pump(T).unwrap();
        let mut results = Vec::new();
        while results.is_empty() {
            let (kind, data) = brain.next();
            if kind == "computer.command.results" {
                results.extend(data["results"].as_array().unwrap().clone());
            }
        }
        assert_eq!(results[0]["error"], json!(error));
        assert!(h.posted.borrow().is_empty(), "nothing went out");
    }
}

#[test]
fn a_picture_before_an_action_never_lends_its_elements_to_the_next_one() {
    // Reading them would hold up the list of the picture after the action. But
    // when that one looks the same, the list from before both is not its own.
    let (mut c, mut brain, h) = quick_session(false);
    let press = json!([{"cmd_id": "c1", "line": "press a", "frame_seq": 1, "mode": "background"}]);
    h.tree.borrow_mut().push(button("New", [100, 350, 80, 30], true));
    redraw(&h, 1);
    *h.drawn.borrow_mut() = Some(true);
    assert_eq!(with_pictures(&mut brain, &mut c, press.clone()).0, 1);
    assert!(brain.idle());
    assert_eq!(h.ax_reads.borrow().len(), 1, "not read for it");
    quick(&mut c, &mut brain);
    c.pump(Duration::ZERO).unwrap();
    let list = brain.expect("ax.elements");
    assert_eq!(
        (&list["frame_seq"], &list["unchanged"]),
        (&json!(3), &Value::Null),
        "read anew"
    );
    assert_eq!(h.ax_reads.borrow().len(), 2);
    // One that shows what the last did changes nothing about the lists.
    *h.drawn.borrow_mut() = Some(true);
    let next = json!([{"cmd_id": "c2", "line": "press a", "frame_seq": 3, "mode": "background"}]);
    assert_eq!(with_pictures(&mut brain, &mut c, next).0, 1);
    quick(&mut c, &mut brain);
    let list = brain.expect("ax.elements");
    assert_eq!((&list["frame_seq"], &list["unchanged"]), (&json!(5), &json!(true)));
    assert_eq!(h.ax_reads.borrow().len(), 2);
}
