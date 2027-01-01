//! Drive mode's rules, the same on X11 (XTest) and Wayland (the RemoteDesktop
//! portal), over a small OS seam ([`DriveOs`]) so they are tested on any OS:
//!
//! - what the agent holds down is tracked (`plan::Held`) and let go on Esc
//!   twice, a takeover, a failed post and exit. A key is forgotten only once
//!   its release went out;
//! - nothing starts while the user holds a modifier; the keys the agent holds
//!   itself do not count. Letting go is always allowed;
//! - text goes out one character at a time and drags in small steps, and user
//!   input or a stop between two of them ends the line there;
//! - keys and clicks wait until the app had time to get the click before them;
//! - in Private mode the pointer stays on the bound app's windows and keys go
//!   out only while it is in front, checked again for every character.

use std::time::{Duration, Instant};

use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;

use crate::input::{self, Op};
use crate::keysyms;

/// The pause between typed characters (xdotool's default), and the longest a
/// whole line may pause: the brain waits 30 s for a command.
pub const TYPE_GAP: Duration = Duration::from_millis(12);
pub const TYPE_BUDGET: Duration = Duration::from_secs(20);
/// A drag moves in this many steps, this far apart: toolkits start a drag
/// only after they saw the pointer move with the button down.
pub const DRAG_STEPS: u32 = 16;
pub const DRAG_GAP: Duration = Duration::from_millis(12);

/// How long an app gets for a click before the keys or the click after it,
/// where nothing tells that it has it. Web engines hand the page a click only once it is
/// done with the pointer's move there, and do not hold back keys meanwhile:
/// sent at once, the first letters come before the click and are lost.
pub const CLICK_GAP: Duration = Duration::from_millis(60);

/// And for the keys before a click: WebKit gives the page one key at a time, and
/// a click at once, so a click sent too soon overtakes the last letters, and the
/// next field gets them. Per key, on top of `CLICK_GAP`, and never more than `TYPED_MOST`.
pub const TYPED_GAP: Duration = Duration::from_millis(10);
pub const TYPED_MOST: Duration = Duration::from_secs(2);

pub const USER_HOLDS_MODIFIER: &str =
    "bad_command: release Shift, Ctrl, Alt, AltGr and Super before Freefall uses the keyboard or mouse";
pub const INTERRUPTED: &str = "interrupted: user input or a stop";
/// With ": " and more after it when part of the line went out (the brain's
/// `ran_in_part`); alone when nothing did.
pub const OFF_TARGET: &str = "off_target_window";
pub const OFF_TARGET_NOW: &str = "off_target_window: the app is no longer in front";

/// What drive mode needs from the display server.
pub trait DriveOs {
    /// Send one operation now. `Op::Sleep` never reaches it.
    fn send(&mut self, op: &Op) -> Result<(), String>;
    /// Everything sent so far reached the display server.
    fn sync(&mut self) -> Result<(), String>;
    /// Whether the user holds a modifier that is not in `agent` (keysyms).
    /// A server that does not say (Wayland) answers false.
    fn user_holds_modifier(&mut self, agent: &[u32]) -> Result<bool, String>;
    /// Get the characters of the coming line ready (borrowed keycodes).
    fn prepare(&mut self, _keysyms: &[u32]) -> Result<(), String> {
        Ok(())
    }
    /// A count of user input (keys, buttons, scrolling) and stops. Any change
    /// ends the line; `u64::MAX` is a monitor that died.
    fn user_input(&self) -> u64;
    /// The pointer now, in global points.
    fn pointer(&mut self) -> Result<(f64, f64), String>;
    /// Private mode: whether the window at a point, and the window with the
    /// keyboard, are the bound app's.
    fn point_on_target(&mut self, x: f64, y: f64, target: TargetBinding) -> Result<bool, String>;
    fn keys_on_target(&mut self, target: TargetBinding) -> Result<bool, String>;
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    /// A mouse button goes down next.
    fn before_click(&mut self) {}
    /// Keys or a click go out next, and the last click did so long ago: wait
    /// until the app has it, or had the time.
    fn after_click(&mut self, ago: Duration) {
        self.sleep(CLICK_GAP.saturating_sub(ago));
    }
    /// A click goes out next, and the last of `keys` keys did so long ago: wait
    /// until the app has them, or had the time.
    fn after_keys(&mut self, ago: Duration, keys: u32) {
        self.sleep(after_keys(keys).saturating_sub(ago));
    }
    /// The usual pause between typed characters.
    fn type_gap(&self) -> Duration {
        TYPE_GAP
    }
}

/// How long a click waits after the last of `keys` keys, where nothing tells
/// that the app has them.
pub fn after_keys(keys: u32) -> Duration {
    (CLICK_GAP + TYPED_GAP.saturating_mul(keys)).min(TYPED_MOST)
}

/// The pause between characters for a line of `chars`: the usual one, less
/// for a line that would otherwise outlast the brain's wait.
pub fn type_gap(usual: Duration, chars: usize) -> Duration {
    usual.min(TYPE_BUDGET / chars.max(1) as u32)
}

/// Posts drive-mode events and remembers what it holds down.
#[derive(Debug, Default)]
pub struct Driver {
    held: Held,
    /// When the last click went out, until keys or another click follow it.
    clicked: Option<Instant>,
    /// When the last key went out, and how many did, until a click follows them.
    typed: Option<(Instant, u32)>,
}

impl Driver {
    pub fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn held_keysyms(&self) -> Vec<u32> {
        self.held
            .keys()
            .iter()
            .filter_map(|k| keysyms::keysym(k).ok())
            .collect()
    }

    /// Post `events`. On any error everything the agent held is let go before
    /// the error comes back.
    pub fn post(
        &mut self,
        os: &mut dyn DriveOs,
        events: &[PlannedEvent],
        target: Option<TargetBinding>,
    ) -> Result<(), String> {
        let sent = self.run(os, events, target);
        if sent.is_err() {
            // The first error is the one to report; what could not be let go
            // stays in `held`, so the session tries again.
            let _ = self.release(os, true);
        }
        sent
    }

    fn run(
        &mut self,
        os: &mut dyn DriveOs,
        events: &[PlannedEvent],
        target: Option<TargetBinding>,
    ) -> Result<(), String> {
        // One Return per line break, whatever system the text came from.
        let events: Vec<PlannedEvent> = events
            .iter()
            .map(|e| match e {
                PlannedEvent::Unicode { text } => PlannedEvent::Unicode {
                    text: text.replace("\r\n", "\n").replace('\r', "\n"),
                },
                other => other.clone(),
            })
            .collect();
        // The whole line is checked before anything goes out.
        let ops = input::ops(&events)?;
        let releases_only = events
            .iter()
            .all(|e| matches!(e, PlannedEvent::KeyUp { .. } | PlannedEvent::MouseUp { .. }));
        let before = os.user_input();
        if before == u64::MAX {
            return Err(INTERRUPTED.into());
        }
        let presses = |e: &PlannedEvent| {
            matches!(
                e,
                PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } | PlannedEvent::MouseDown { .. }
            )
        };
        if events.iter().any(presses)
            && let Some(at) = self.clicked.take()
        {
            os.after_click(at.elapsed());
            if os.user_input() != before {
                return Err(INTERRUPTED.into());
            }
        }
        if events.iter().any(|e| matches!(e, PlannedEvent::MouseDown { .. }))
            && let Some((at, keys)) = self.typed.take()
        {
            os.after_keys(at.elapsed(), keys);
            if os.user_input() != before {
                return Err(INTERRUPTED.into());
            }
        }
        if !releases_only {
            if os.user_holds_modifier(&self.held_keysyms())? {
                return Err(USER_HOLDS_MODIFIER.into());
            }
            if let Some(t) = target {
                require_on_target(os, &events, t)?;
            }
        }
        let typed: Vec<u32> = ops
            .iter()
            .filter_map(|o| match o {
                Op::Key { keysym, press: true } => Some(*keysym),
                _ => None,
            })
            .collect();
        os.prepare(&typed)?;
        for e in &events {
            match e {
                PlannedEvent::Unicode { text } => self.type_text(os, text, before, target)?,
                PlannedEvent::MouseMove { x, y } if self.dragging() => self.drag_to(os, (*x, *y), before, target)?,
                PlannedEvent::Sleep { ms } => {
                    os.sync()?;
                    os.sleep(Duration::from_millis(*ms));
                }
                _ => {
                    // Remembered first: a press that failed half way is let
                    // go too, and letting go of a key that is up is harmless.
                    let releases = matches!(e, PlannedEvent::KeyUp { .. } | PlannedEvent::MouseUp { .. });
                    if !releases {
                        self.held.apply(e);
                    }
                    if matches!(e, PlannedEvent::MouseDown { .. }) {
                        os.before_click();
                    }
                    for op in input::ops(std::slice::from_ref(e))? {
                        os.send(&op)?;
                    }
                    if releases {
                        self.held.apply(e);
                    }
                    if matches!(e, PlannedEvent::MouseUp { .. }) {
                        self.clicked = Some(Instant::now());
                    }
                }
            }
        }
        os.sync()?;
        if !typed.is_empty() {
            let keys = self.typed.map_or(0, |(_, n)| n).saturating_add(typed.len() as u32);
            self.typed = Some((Instant::now(), keys));
        }
        Ok(())
    }

    fn dragging(&self) -> bool {
        self.held.names().iter().any(|n| n.starts_with("mouse_"))
    }

    /// Between two characters or drag steps: still ours to go on?
    fn check(&self, os: &mut dyn DriveOs, before: u64) -> Result<(), String> {
        // None was held when the line began, so a modifier that is down now is
        // the user's input too, seen before the monitor told of it.
        if os.user_input() != before || os.user_holds_modifier(&self.held_keysyms())? {
            return Err(INTERRUPTED.into());
        }
        Ok(())
    }

    fn type_text(
        &mut self,
        os: &mut dyn DriveOs,
        text: &str,
        before: u64,
        target: Option<TargetBinding>,
    ) -> Result<(), String> {
        let gap = type_gap(os.type_gap(), text.chars().count());
        for (i, c) in text.chars().enumerate() {
            if i > 0 {
                os.sync()?;
                os.sleep(gap);
                self.check(os, before)?;
                if let Some(t) = target
                    && !os.keys_on_target(t)?
                {
                    return Err(OFF_TARGET_NOW.into());
                }
            }
            let mut buf = [0u8; 4];
            let one = PlannedEvent::Unicode {
                text: c.encode_utf8(&mut buf).to_string(),
            };
            for op in input::ops(std::slice::from_ref(&one))? {
                os.send(&op)?;
            }
        }
        Ok(())
    }

    fn drag_to(
        &mut self,
        os: &mut dyn DriveOs,
        to: (f64, f64),
        before: u64,
        target: Option<TargetBinding>,
    ) -> Result<(), String> {
        let from = os.pointer()?;
        for step in 1..=DRAG_STEPS {
            os.sync()?;
            os.sleep(DRAG_GAP);
            self.check(os, before)?;
            let t = step as f64 / DRAG_STEPS as f64;
            let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            if let Some(app) = target
                && !os.point_on_target(x, y, app)?
            {
                return Err(format!("{OFF_TARGET}: the drag left the app"));
            }
            os.send(&Op::Motion { x, y })?;
        }
        self.held.apply(&PlannedEvent::MouseMove { x: to.0, y: to.1 });
        os.sync()?;
        // The drop target sees the pointer before the button goes up.
        os.sleep(DRAG_GAP);
        Ok(())
    }

    /// Let go of everything held; `back`: a stop, so a held button first goes
    /// back to where it went down (`Held::let_go_events`). Every release is
    /// tried even when one fails, and what failed stays held.
    pub fn release(&mut self, os: &mut dyn DriveOs, back: bool) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let events = if back {
            self.held.let_go_events()
        } else {
            self.held.release_events()
        };
        let mut failed = None;
        for e in &events {
            let sent = input::ops(std::slice::from_ref(e)).and_then(|ops| ops.iter().try_for_each(|op| os.send(op)));
            match sent {
                Ok(()) => self.held.apply(e),
                Err(err) => failed = failed.or(Some(err)),
            }
        }
        if let Err(err) = os.sync() {
            failed = failed.or(Some(err));
        }
        match failed {
            None => Ok(names),
            Some(err) => Err(format!("could not let go of {}: {err}", self.held.names().join(", "))),
        }
    }
}

/// Private mode: every point of the line is on the bound app, and keys go out
/// only while it is in front.
fn require_on_target(os: &mut dyn DriveOs, events: &[PlannedEvent], target: TargetBinding) -> Result<(), String> {
    let mut at = os.pointer()?;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if !os.point_on_target(at.0, at.1, target)? {
                    return Err(OFF_TARGET.into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. }
                if !os.point_on_target(at.0, at.1, target)? =>
            {
                return Err(OFF_TARGET.into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !os.keys_on_target(target)? => {
                return Err(OFF_TARGET.into());
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::lines::parse;
    use freefall_client_core::plan::{Mapping, plan};

    const MAP: Mapping = Mapping {
        region: [0.0, 0.0, 1000.0, 800.0],
        frame: [1000, 800],
    };
    const APP: TargetBinding = TargetBinding { pid: 9, start_time: 3 };

    /// A display server that writes down what it got.
    #[derive(Default)]
    struct Fake {
        sent: Vec<Op>,
        input: u64,
        /// The user touches something after this many operations.
        touch_after: Option<usize>,
        modifier: bool,
        /// The user presses a modifier after this many operations, and the
        /// monitor has not told of it yet.
        modifier_after: Option<usize>,
        saw_agent: Vec<Vec<u32>>,
        pointer: (f64, f64),
        /// Private mode: x below this is the app; keys go to it.
        app_width: f64,
        /// Another window covers the app between these x.
        covered: Option<(f64, f64)>,
        in_front: bool,
        /// The app loses the front after this many operations.
        front_until: Option<usize>,
        /// Sending fails from this operation on, for this many operations.
        fail: Option<(usize, usize)>,
        tried: usize,
        slept: Duration,
        /// The user touches something during the next pause.
        touch_asleep: bool,
        prepared: Vec<u32>,
    }

    impl DriveOs for Fake {
        fn send(&mut self, op: &Op) -> Result<(), String> {
            let n = self.tried;
            self.tried += 1;
            if self.fail.is_some_and(|(from, count)| n >= from && n < from + count) {
                return Err("the server went away".into());
            }
            if let Op::Motion { x, y } = op {
                self.pointer = (*x, *y);
            }
            self.sent.push(op.clone());
            if self.touch_after.is_some_and(|k| self.sent.len() >= k) {
                self.input += 1;
                self.touch_after = None;
            }
            Ok(())
        }
        fn sync(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn user_holds_modifier(&mut self, agent: &[u32]) -> Result<bool, String> {
            self.saw_agent.push(agent.to_vec());
            Ok(self.modifier || self.modifier_after.is_some_and(|n| self.sent.len() >= n))
        }
        fn prepare(&mut self, k: &[u32]) -> Result<(), String> {
            self.prepared = k.to_vec();
            Ok(())
        }
        fn user_input(&self) -> u64 {
            self.input
        }
        fn pointer(&mut self) -> Result<(f64, f64), String> {
            Ok(self.pointer)
        }
        fn point_on_target(&mut self, x: f64, _y: f64, _t: TargetBinding) -> Result<bool, String> {
            Ok(x < self.app_width && !self.covered.is_some_and(|(from, to)| from < x && x < to))
        }
        fn keys_on_target(&mut self, _t: TargetBinding) -> Result<bool, String> {
            Ok(self.in_front && self.front_until.is_none_or(|n| self.sent.len() < n))
        }
        fn sleep(&mut self, d: Duration) {
            self.slept += d;
            self.input += u64::from(std::mem::take(&mut self.touch_asleep));
        }
    }

    fn line(d: &mut Driver, os: &mut Fake, l: &str) -> Result<(), String> {
        d.post(os, &plan(&parse(l).unwrap(), &MAP).unwrap(), None)
    }

    fn private(d: &mut Driver, os: &mut Fake, l: &str) -> Result<(), String> {
        d.post(os, &plan(&parse(l).unwrap(), &MAP).unwrap(), Some(APP))
    }

    fn key(keysym: u32, press: bool) -> Op {
        Op::Key { keysym, press }
    }

    #[test]
    fn a_hold_is_remembered_left_out_of_the_guard_and_can_be_released() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "hold shift").unwrap();
        assert_eq!(d.held(), ["shift"]);
        line(&mut d, &mut os, "click 10 10").unwrap();
        assert_eq!(
            os.saw_agent.last().unwrap(),
            &[0xffe1],
            "the agent's own Shift is named"
        );
        line(&mut d, &mut os, "release shift").unwrap();
        assert!(d.held().is_empty());
        assert_eq!(os.sent.last(), Some(&key(0xffe1, false)));
    }

    #[test]
    fn a_stop_lets_go_of_everything_the_button_where_it_went_down() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        for l in ["move 100 100", "hold mouse", "move 400 300", "hold control"] {
            line(&mut d, &mut os, l).unwrap();
        }
        os.sent.clear();
        assert_eq!(d.release(&mut os, true).unwrap(), ["control", "mouse_left"]);
        assert!(matches!(os.sent[0], Op::Motion { x, y } if (x - 100.5).abs() < 0.01 && (y - 100.5).abs() < 0.01));
        assert!(matches!(os.sent[1], Op::Button { press: false, .. }));
        assert_eq!(os.sent[2], key(0xffe3, false));
        assert!(d.release(&mut os, true).unwrap().is_empty(), "once");
    }

    #[test]
    fn a_release_that_failed_is_not_forgotten() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "hold control").unwrap();
        line(&mut d, &mut os, "hold shift").unwrap();
        os.fail = Some((os.tried, 1)); // Shift's release fails, Control's works
        let err = d.release(&mut os, true).unwrap_err();
        assert!(err.contains("shift") && !err.contains("control"), "{err}");
        assert_eq!(d.held(), ["shift"]);
        assert_eq!(d.release(&mut os, true).unwrap(), ["shift"], "the next try lets go");
    }

    #[test]
    fn a_post_that_breaks_half_way_leaves_nothing_down() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        // Control goes down, then the server refuses the next key once.
        os.fail = Some((1, 1));
        assert!(line(&mut d, &mut os, "press ctrl+s").unwrap_err().contains("went away"));
        assert!(d.held().is_empty(), "{:?}", d.held());
        assert_eq!(os.sent.last(), Some(&key(0xffe3, false)));
    }

    #[test]
    fn the_users_modifier_stops_input_but_never_a_release() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "hold shift").unwrap();
        os.modifier = true;
        os.sent.clear();
        line(&mut d, &mut os, "release shift").unwrap();
        assert_eq!(os.sent, [key(0xffe1, false)]);
        assert_eq!(line(&mut d, &mut os, "click 5 5").unwrap_err(), USER_HOLDS_MODIFIER);
        assert_eq!(os.sent.len(), 1, "nothing was clicked");
    }

    #[test]
    fn keys_and_clicks_wait_for_the_click_before_them_once() {
        for next in ["type \"a\"", "press ctrl+a", "hold shift", "click 20 20"] {
            let (mut d, mut os) = (Driver::default(), Fake::default());
            line(&mut d, &mut os, "double 10 10").unwrap();
            assert_eq!(os.slept, Duration::ZERO, "nothing before it, and a double click is one");
            line(&mut d, &mut os, "move 15 15").unwrap();
            assert_eq!(os.slept, Duration::ZERO, "a move waits for nothing");
            line(&mut d, &mut os, next).unwrap();
            let once = os.slept;
            assert!(once > CLICK_GAP / 2 && once <= CLICK_GAP, "{next}: {once:?}");
            if !next.starts_with("click") {
                line(&mut d, &mut os, "press a").unwrap();
                assert_eq!(os.slept, once, "only the first after {next} waits");
            }
        }
    }

    #[test]
    fn a_click_waits_for_the_keys_before_it_once() {
        for next in ["click 20 20", "double 20 20", "drag 20 20 60 60", "hold mouse"] {
            let (mut d, mut os) = (Driver::default(), Fake::default());
            line(&mut d, &mut os, "press a").unwrap();
            line(&mut d, &mut os, r#"type "bcd""#).unwrap();
            let typing = os.slept;
            line(&mut d, &mut os, "move 15 15").unwrap();
            assert_eq!(os.slept, typing, "a move waits for nothing");
            line(&mut d, &mut os, next).unwrap();
            let drag = DRAG_GAP * if next.starts_with("drag") { DRAG_STEPS + 1 } else { 0 };
            let waited = os.slept - typing - drag;
            assert!(waited > after_keys(3) && waited <= after_keys(4), "{next}: {waited:?}");
            line(&mut d, &mut os, "release mouse").unwrap();
            let before = os.slept;
            line(&mut d, &mut os, "click 20 20").unwrap();
            assert!(os.slept - before <= CLICK_GAP, "only the first after them waits");
        }
        assert_eq!(after_keys(u32::MAX), TYPED_MOST, "however long the text was");
    }

    #[test]
    fn a_click_long_after_keys_does_not_wait() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "press a").unwrap();
        std::thread::sleep(after_keys(1));
        line(&mut d, &mut os, "click 10 10").unwrap();
        assert_eq!(os.slept, Duration::ZERO);
    }

    #[test]
    fn user_input_while_a_click_waits_for_keys_sends_no_click() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "press a").unwrap();
        os.sent.clear();
        os.touch_asleep = true;
        assert_eq!(line(&mut d, &mut os, "click 10 10").unwrap_err(), INTERRUPTED);
        assert!(os.sent.is_empty(), "{:?}", os.sent);
    }

    #[test]
    fn keys_long_after_a_click_do_not_wait() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "click 10 10").unwrap();
        std::thread::sleep(CLICK_GAP);
        line(&mut d, &mut os, "type \"a\"").unwrap();
        assert_eq!(os.slept, Duration::ZERO);
    }

    #[test]
    fn user_input_while_keys_wait_for_a_click_sends_none_of_them() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "click 10 10").unwrap();
        os.sent.clear();
        os.touch_asleep = true;
        assert_eq!(line(&mut d, &mut os, "type \"abc\"").unwrap_err(), INTERRUPTED);
        assert!(os.sent.is_empty(), "{:?}", os.sent);
    }

    #[test]
    fn user_input_or_a_stop_ends_typing_between_characters() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        os.touch_after = Some(6); // three characters, down and up
        assert_eq!(line(&mut d, &mut os, r#"type "abcdefgh""#).unwrap_err(), INTERRUPTED);
        assert_eq!(os.sent.len(), 6, "{:?}", os.sent);
        // Shift was up when the line began, so this is the user's input as well.
        let mut os = Fake {
            modifier_after: Some(6),
            ..Default::default()
        };
        assert_eq!(line(&mut d, &mut os, r#"type "abcdefgh""#).unwrap_err(), INTERRUPTED);
        assert_eq!(os.sent.len(), 6, "{:?}", os.sent);
        // A monitor that died can stop nothing, so nothing is posted.
        let mut os = Fake {
            input: u64::MAX,
            ..Default::default()
        };
        assert_eq!(line(&mut d, &mut os, "click 5 5").unwrap_err(), INTERRUPTED);
        assert!(os.sent.is_empty());
    }

    #[test]
    fn a_drag_moves_in_steps_and_a_stop_during_it_drops_nothing_on_the_way() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        line(&mut d, &mut os, "drag 100 100 500 300").unwrap();
        let moves = os.sent.iter().filter(|o| matches!(o, Op::Motion { .. })).count();
        assert_eq!(moves, 1 + DRAG_STEPS as usize);
        assert_eq!(os.pointer, (500.5, 300.5));
        assert!(matches!(os.sent.last(), Some(Op::Button { press: false, .. })));
        assert!(d.held().is_empty());

        let mut os = Fake {
            touch_after: Some(6),
            ..Default::default()
        };
        assert_eq!(line(&mut d, &mut os, "drag 100 100 500 300").unwrap_err(), INTERRUPTED);
        assert_eq!(os.pointer, (100.5, 100.5), "let go where it was picked up");
        assert!(matches!(os.sent.last(), Some(Op::Button { press: false, .. })));
        assert!(d.held().is_empty());
    }

    #[test]
    fn private_mode_keeps_the_pointer_and_the_keys_on_the_app() {
        let mut d = Driver::default();
        let mut os = Fake {
            app_width: 300.0,
            in_front: true,
            ..Default::default()
        };
        private(&mut d, &mut os, "click 100 100").unwrap();
        os.sent.clear();
        assert_eq!(private(&mut d, &mut os, "click 400 100").unwrap_err(), OFF_TARGET);
        assert!(os.sent.is_empty(), "checked before anything goes out");
        assert_eq!(
            private(&mut d, &mut os, "drag 100 100 400 100").unwrap_err(),
            OFF_TARGET
        );
        assert!(os.sent.is_empty());
        // A window over the way there: the brain must hear that it began.
        os.covered = Some((150.0, 200.0));
        let left = private(&mut d, &mut os, "drag 100 100 250 100").unwrap_err();
        assert!(left.starts_with("off_target_window: "), "{left}");
        assert!(d.held().is_empty());
        os.covered = None;
        os.sent.clear();
        os.front_until = Some(4); // another window comes up after two characters
        assert!(
            private(&mut d, &mut os, r#"type "secret""#)
                .unwrap_err()
                .starts_with(OFF_TARGET)
        );
        assert_eq!(os.sent.len(), 4);
        os.in_front = false;
        os.sent.clear();
        assert_eq!(private(&mut d, &mut os, "press return").unwrap_err(), OFF_TARGET);
        assert!(os.sent.is_empty());
    }

    #[test]
    fn long_text_fits_the_brains_wait_and_line_breaks_are_one_return() {
        assert_eq!(type_gap(TYPE_GAP, 0), TYPE_GAP);
        assert_eq!(type_gap(TYPE_GAP, 10), TYPE_GAP);
        assert!(type_gap(TYPE_GAP, 10_000) * 10_000 <= TYPE_BUDGET);
        let (mut d, mut os) = (Driver::default(), Fake::default());
        d.post(&mut os, &[PlannedEvent::Unicode { text: "a\r\nb".into() }], None)
            .unwrap();
        let downs: Vec<u32> = os
            .sent
            .iter()
            .filter_map(|o| match o {
                Op::Key { keysym, press: true } => Some(*keysym),
                _ => None,
            })
            .collect();
        assert_eq!(downs, [0x61, 0xff0d, 0x62]);
        assert_eq!(os.slept, TYPE_GAP * 2);
    }

    #[test]
    fn a_bad_line_posts_nothing_at_all() {
        let (mut d, mut os) = (Driver::default(), Fake::default());
        let bad = [
            PlannedEvent::KeyDown { key: "ctrl".into() },
            PlannedEvent::KeyDown { key: "hyper".into() },
        ];
        assert!(d.post(&mut os, &bad, None).is_err());
        assert!(
            d.post(&mut os, &[PlannedEvent::Unicode { text: "ok\u{7}".into() }], None)
                .is_err()
        );
        assert!(os.sent.is_empty(), "{:?}", os.sent);
        assert!(d.held().is_empty());
    }
}
