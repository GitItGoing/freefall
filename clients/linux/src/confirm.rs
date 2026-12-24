//! The safety gate's questions as desktop notifications with Allow and Deny
//! (org.freedesktop.Notifications). The idea and the window rule come from
//! beruscoder's public #2850.
//!
//! The question must not need the terminal: clicking there would move the
//! keyboard focus, and the text being asked about would land in the terminal.
//! Only the Allow button allows. Closing the notification, no answer in time
//! or no notification service means no.
//!
//! A yes is for one window. Another window can come to the front while the
//! user reads, and an approved Return there could send a message. So a yes
//! brings the window back, and the command is refused unless that window is
//! still in front when the input goes out ([`Windows`]).

use std::time::{Duration, Instant};

use freefall_client_core::backend::Confirmer;
use freefall_client_core::protocol::ConfirmRequest;

/// A yes sooner than this after the question appeared was a click meant for
/// something else: the question is shown again.
pub const TOO_FAST: Duration = Duration::from_millis(500);
/// The longest line shown, and the longest window title.
const MAX_LINE: usize = 400;
const MAX_TITLE: usize = 80;

/// Said to the agent when the window of an approved command is gone or behind.
pub const WINDOW_CHANGED: &str = "bad_command: the window you approved this for is not in front any more";

/// The window in front, as far as the desktop says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Front {
    /// Its id (compared, never shown) and its title when that is known.
    Window { id: String, title: Option<String> },
    /// This desktop does not say (Wayland, an app without accessibility).
    Unknown,
    /// It does not matter: Background mode acts on its one app wherever that
    /// is, and dry-run on none.
    Any,
}

pub trait Windows {
    /// The window with the keyboard, once it stopped changing: a click just
    /// before the question may still be raising one. An error: the desktop
    /// says which window that is, and there is none.
    fn settled_front(&mut self) -> Result<Front, String>;
    /// Whether window `id` is in front, after giving it the keyboard again
    /// when `bring` and the desktop allows that.
    fn is_front(&mut self, id: &str, bring: bool) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Allow,
    /// Deny, or the notification was closed.
    Deny,
}

/// Outside drive mode: a yes has nothing to do with the window in front.
pub struct AnyWindow;

impl Windows for AnyWindow {
    fn settled_front(&mut self) -> Result<Front, String> {
        Ok(Front::Any)
    }
    fn is_front(&mut self, _id: &str, _bring: bool) -> bool {
        true
    }
}

/// Where the question is shown.
pub trait Notifier {
    /// Show it, replacing nothing; returns its id.
    fn show(&mut self, title: &str, body: &str) -> Result<u32, String>;
    fn close(&mut self, id: u32);
    /// Buttons pressed since the last call, and when. An error: the service
    /// went away.
    fn pressed(&mut self) -> Result<Vec<(u32, Button, Instant)>, String>;
}

struct Open {
    id: u32,
    shown: Instant,
    body: String,
}

pub struct Notifications {
    notifier: Box<dyn Notifier>,
    windows: Box<dyn Windows>,
    open: Option<Open>,
    /// The window of the open or approved question.
    window: Option<String>,
}

const TITLE: &str = "Freefall asks before it acts";

impl Notifications {
    pub fn new(notifier: Box<dyn Notifier>, windows: Box<dyn Windows>) -> Self {
        Notifications {
            notifier,
            windows,
            open: None,
            window: None,
        }
    }

    fn show(&mut self, body: String) -> Result<(), String> {
        let id = self.notifier.show(TITLE, &body)?;
        self.open = Some(Open {
            id,
            shown: Instant::now(),
            body,
        });
        Ok(())
    }
}

/// Text from the model or an app, for one line of the question: no control
/// or direction characters that could rewrite what the user reads, and what
/// is cut is counted, so a long line can not hide its end.
fn one_line(text: &str, max: usize) -> String {
    let clean: Vec<char> = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(
            |c| !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'),
        )
        .collect();
    if clean.len() <= max {
        return clean.into_iter().collect();
    }
    let head: String = clean[..max / 2].iter().collect();
    let tail: String = clean[clean.len() - max / 2..].iter().collect();
    let cut = clean.len() - max / 2 * 2;
    format!("{head} [... {cut} more characters ...] {tail}")
}

fn body(summary: &str, front: &Front) -> String {
    let what = one_line(summary, MAX_LINE);
    match front {
        Front::Any => what,
        Front::Window { title: Some(t), .. } if !t.trim().is_empty() => {
            format!("{what}\nIn window: {}", one_line(t, MAX_TITLE))
        }
        Front::Window { .. } => format!("{what}\nIn the window in front now"),
        Front::Unknown => {
            format!(
                "{what}\nThis desktop does not tell Freefall which window is in front: check that it is the right one"
            )
        }
    }
}

impl Confirmer for Notifications {
    fn ask(&mut self, r: &ConfirmRequest) -> Result<(), String> {
        let front = self.windows.settled_front()?;
        self.window = match &front {
            Front::Window { id, .. } => Some(id.clone()),
            Front::Unknown | Front::Any => None,
        };
        self.show(body(&r.summary, &front))
    }

    fn answer(&mut self) -> Result<Option<bool>, String> {
        let pressed = self.notifier.pressed()?;
        let Some(open) = &self.open else {
            return Ok(None);
        };
        let Some((_, button, at)) = pressed.into_iter().find(|(id, ..)| *id == open.id) else {
            return Ok(None);
        };
        // When it was pressed, not when it is read: a screenshot in between
        // must not turn an accidental click into a yes.
        let fast = at.saturating_duration_since(open.shown) < TOO_FAST;
        let text = open.body.clone();
        self.open = None;
        if button == Button::Deny {
            return Ok(Some(false));
        }
        if fast {
            self.show(text)?;
            return Ok(None);
        }
        let back = self.window.clone().is_none_or(|w| self.windows.is_front(&w, true));
        if !back {
            return Err("the window it was for could not be brought back".into());
        }
        Ok(Some(true))
    }

    fn ready(&mut self) -> Result<(), String> {
        match self.window.take() {
            Some(w) if !self.windows.is_front(&w, false) => Err(WINDOW_CHANGED.into()),
            _ => Ok(()),
        }
    }

    fn cancel(&mut self) {
        if let Some(open) = self.open.take() {
            self.notifier.close(open.id);
        }
    }
}

/// The session ended: a button pressed later answers nothing.
impl Drop for Notifications {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(target_os = "linux")]
pub use desktop::{Desktop, FocusWindows, X11Windows};

#[cfg(target_os = "linux")]
mod desktop {
    use std::collections::HashMap;
    use std::sync::mpsc::{Receiver, TryRecvError, channel};
    use std::time::{Duration, Instant};

    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::Value;

    use super::{Button, Front, Notifier, Windows};
    use crate::atspi::{Source, active_frame};
    use crate::atspi_dbus::DbusSource;
    use crate::x11::X11;

    const SERVICE: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    const CALL_TIMEOUT: Duration = Duration::from_secs(5);
    /// Critical: shown in Do Not Disturb, and it stays until answered.
    const CRITICAL: u8 = 2;
    /// How long a window may take to come to the front.
    const FRONT_WAIT: Duration = Duration::from_millis(1500);
    const FRONT_POLL: Duration = Duration::from_millis(50);

    fn e<E: std::fmt::Display>(err: E) -> String {
        format!("notifications: {err}")
    }

    /// The desktop's own notification service.
    pub struct Desktop {
        proxy: Proxy<'static>,
        markup: bool,
        /// Buttons; None: the service went away, and its questions with it.
        rx: Receiver<Option<(u32, Button, Instant)>>,
    }

    /// The button a signal of the service stands for. None: no answer (a
    /// click on the text, or another signal).
    fn button(msg: &zbus::Message) -> Option<(u32, Button)> {
        let body = msg.body();
        match msg.header().member()?.as_str() {
            "ActionInvoked" => match body.deserialize::<(u32, String)>().ok()? {
                (id, key) if key == "allow" => Some((id, Button::Allow)),
                (id, key) if key == "deny" => Some((id, Button::Deny)),
                _ => None,
            },
            "NotificationClosed" => Some((body.deserialize::<(u32, u32)>().ok()?.0, Button::Deny)),
            _ => None,
        }
    }

    impl Desktop {
        /// Err with what is missing when the desktop can not show a question
        /// with buttons.
        pub fn connect() -> Result<Desktop, String> {
            let conn: Connection = zbus::blocking::connection::Builder::session()
                .map_err(e)?
                .method_timeout(CALL_TIMEOUT)
                .build()
                .map_err(e)?;
            let proxy = Proxy::new(&conn, SERVICE, PATH, SERVICE).map_err(e)?;
            let can: Vec<String> = proxy.call("GetCapabilities", &()).map_err(e)?;
            if !can.iter().any(|c| c == "actions") {
                return Err("notifications: this desktop's notifications have no buttons".into());
            }
            let (tx, rx) = channel();
            // Subscribed before the first question, so no answer is missed, and
            // read in the order they were sent: a pressed button also closes
            // the notification. The thread ends with the connection.
            let signals = proxy.receive_all_signals().map_err(e)?;
            let owners = proxy.receive_owner_changed().map_err(e)?;
            let gone = tx.clone();
            std::thread::Builder::new()
                .name("freefall-notification-service".into())
                .spawn(move || {
                    for owner in owners {
                        if owner.is_none() && gone.send(None).is_err() {
                            return;
                        }
                    }
                })
                .map_err(e)?;
            std::thread::Builder::new()
                .name("freefall-notification".into())
                .spawn(move || {
                    for msg in signals {
                        if let Some((id, b)) = button(&msg)
                            && tx.send(Some((id, b, Instant::now()))).is_err()
                        {
                            return;
                        }
                    }
                })
                .map_err(e)?;
            Ok(Desktop {
                proxy,
                markup: can.iter().any(|c| c == "body-markup"),
                rx,
            })
        }
    }

    impl Notifier for Desktop {
        fn show(&mut self, title: &str, body: &str) -> Result<u32, String> {
            // Nothing from before this question answers it.
            while self.rx.try_recv().is_ok() {}
            // The model's words are text, never markup.
            let body = if self.markup {
                body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
            } else {
                body.to_string()
            };
            let hints = HashMap::from([("urgency", Value::from(CRITICAL)), ("transient", Value::from(false))]);
            self.proxy
                .call(
                    "Notify",
                    &(
                        "Freefall",
                        0u32,
                        "dialog-question",
                        title,
                        body,
                        ["allow", "Allow", "deny", "Deny"].as_slice(),
                        hints,
                        0i32, // no time limit of its own: the session closes it
                    ),
                )
                .map_err(e)
        }

        fn close(&mut self, id: u32) {
            let _ = self.proxy.call::<_, _, ()>("CloseNotification", &(id,));
        }

        fn pressed(&mut self) -> Result<Vec<(u32, Button, Instant)>, String> {
            let mut out = Vec::new();
            loop {
                match self.rx.try_recv() {
                    Ok(Some(p)) => out.push(p),
                    Err(TryRecvError::Empty) => return Ok(out),
                    // An answer it gave before that still counts.
                    Ok(None) | Err(TryRecvError::Disconnected) if !out.is_empty() => return Ok(out),
                    Ok(None) | Err(TryRecvError::Disconnected) => {
                        return Err("the notification service went away".into());
                    }
                }
            }
        }
    }

    /// Look until `now` gives the same answer twice in a row that `wanted`
    /// accepts; None when it never did.
    fn settle<T: PartialEq>(mut now: impl FnMut() -> T, wanted: impl Fn(&T) -> bool) -> Option<T> {
        let deadline = Instant::now() + FRONT_WAIT;
        let mut last = now();
        while Instant::now() < deadline {
            std::thread::sleep(FRONT_POLL);
            let next = now();
            if next == last && wanted(&next) {
                return Some(next);
            }
            last = next;
        }
        None
    }

    /// X11: the window manager's active window.
    pub struct X11Windows(pub X11);

    impl Windows for X11Windows {
        fn settled_front(&mut self) -> Result<Front, String> {
            let id = settle(|| self.0.active(), Option::is_some)
                .flatten()
                .ok_or("no window has the keyboard, so an answer would not say where it goes")?;
            Ok(Front::Window {
                id: id.to_string(),
                title: Some(self.0.shown_title(id)),
            })
        }

        fn is_front(&mut self, id: &str, bring: bool) -> bool {
            let Ok(id) = id.parse::<u32>() else { return false };
            if !bring {
                return self.0.active() == Some(id);
            }
            self.0.active() == Some(id) && settle(|| self.0.active(), |w| *w == Some(id)).is_some()
                || self.0.activate(id).is_ok() && settle(|| self.0.active(), |w| *w == Some(id)).is_some()
        }
    }

    /// Wayland: no client may ask which window is in front, but the apps say
    /// so themselves on the accessibility bus. Nothing can be brought back.
    pub struct FocusWindows(pub Option<DbusSource>);

    impl FocusWindows {
        fn now(&mut self) -> Option<String> {
            let src = self.0.as_mut()? as &mut dyn Source;
            active_frame(src).ok().flatten().map(|f| format!("{}{}", f.bus, f.path))
        }
    }

    impl Windows for FocusWindows {
        fn settled_front(&mut self) -> Result<Front, String> {
            Ok(match settle(|| self.now(), Option::is_some).flatten() {
                Some(id) => Front::Window { id, title: None },
                None => Front::Unknown,
            })
        }

        fn is_front(&mut self, id: &str, _bring: bool) -> bool {
            // The shell has the keyboard for a moment after the click.
            settle(|| self.now(), |w| w.as_deref() == Some(id)).is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Screen {
        shown: Vec<String>,
        closed: Vec<u32>,
        pressed: Vec<(u32, Button, Instant)>,
        gone: bool,
        /// Window in front; whether another can be brought back.
        front: Option<&'static str>,
        can_bring: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Screen>>);

    impl Notifier for Fake {
        fn show(&mut self, _title: &str, body: &str) -> Result<u32, String> {
            let mut s = self.0.borrow_mut();
            if s.gone {
                return Err("no service".into());
            }
            s.shown.push(body.into());
            Ok(s.shown.len() as u32)
        }
        fn close(&mut self, id: u32) {
            self.0.borrow_mut().closed.push(id);
        }
        fn pressed(&mut self) -> Result<Vec<(u32, Button, Instant)>, String> {
            let mut s = self.0.borrow_mut();
            if s.gone {
                return Err("no service".into());
            }
            Ok(std::mem::take(&mut s.pressed))
        }
    }

    impl Windows for Fake {
        fn settled_front(&mut self) -> Result<Front, String> {
            match self.0.borrow().front {
                Some("?") => Ok(Front::Unknown),
                Some(id) => Ok(Front::Window {
                    id: id.into(),
                    title: Some("Notes".into()),
                }),
                None => Err("no window has the keyboard".into()),
            }
        }
        fn is_front(&mut self, id: &str, bring: bool) -> bool {
            let s = self.0.borrow();
            s.front == Some(id) || (bring && s.can_bring)
        }
    }

    fn request(summary: &str) -> ConfirmRequest {
        ConfirmRequest {
            confirm_id: "k_1".into(),
            cmd_id: Some("c_1".into()),
            summary: summary.into(),
            countdown_s: 60.0,
        }
    }

    fn asked(front: &'static str) -> (Notifications, Fake) {
        let f = Fake::default();
        f.0.borrow_mut().front = Some(front);
        let mut n = Notifications::new(Box::new(f.clone()), Box::new(f.clone()));
        n.ask(&request("press return")).unwrap();
        // As if the user had read it.
        n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        (n, f)
    }

    fn press(f: &Fake, id: u32, b: Button) {
        f.0.borrow_mut().pressed.push((id, b, Instant::now()));
    }

    #[test]
    fn only_the_allow_button_of_this_question_allows() {
        let (mut n, f) = asked("w1");
        assert_eq!(n.answer(), Ok(None), "still reading");
        press(&f, 99, Button::Allow);
        assert_eq!(n.answer(), Ok(None), "another app's notification");
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(Some(true)));
        assert_eq!(n.ready(), Ok(()));
        let (mut n, f) = asked("w1");
        press(&f, 1, Button::Deny);
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(Some(false)), "the first press counts");
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(None), "answered once");
    }

    #[test]
    fn a_yes_before_anyone_could_read_asks_again() {
        let (mut n, f) = asked("w1");
        n.open.as_mut().unwrap().shown = Instant::now();
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(None));
        assert_eq!(f.0.borrow().shown.len(), 2, "shown again");
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(None), "the old one is over");
        n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        press(&f, 2, Button::Allow);
        assert_eq!(n.answer(), Ok(Some(true)));
        // Read late, after a slow screenshot: it was still pressed too fast.
        let (mut n, f) = asked("w1");
        let shown = Instant::now() - 4 * TOO_FAST;
        n.open.as_mut().unwrap().shown = shown;
        f.0.borrow_mut().pressed.push((1, Button::Allow, shown + TOO_FAST / 2));
        assert_eq!(n.answer(), Ok(None));
        assert_eq!(f.0.borrow().shown.len(), 2, "shown again");
        // A no is never too fast.
        let (mut n, f) = asked("w1");
        n.open.as_mut().unwrap().shown = Instant::now();
        press(&f, 1, Button::Deny);
        assert_eq!(n.answer(), Ok(Some(false)));
    }

    #[test]
    fn a_yes_holds_only_for_the_window_it_was_asked_for() {
        // Another window came up while the user read, and the first is gone.
        let (mut n, f) = asked("w1");
        f.0.borrow_mut().front = Some("w2");
        press(&f, 1, Button::Allow);
        assert!(n.answer().is_err());
        // It could be brought back, but was behind again when the input was due.
        let (mut n, f) = asked("w1");
        f.0.borrow_mut().front = Some("w2");
        f.0.borrow_mut().can_bring = true;
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(Some(true)));
        assert_eq!(n.ready(), Err(WINDOW_CHANGED.into()));
        // No window: nothing to approve.
        let f = Fake::default();
        assert!(
            Notifications::new(Box::new(f.clone()), Box::new(f.clone()))
                .ask(&request("x"))
                .is_err()
        );
        assert!(f.0.borrow().shown.is_empty());
        // A desktop that does not say: the question tells the user so.
        let (mut n, f) = asked("?");
        assert!(f.0.borrow().shown[0].contains("does not tell Freefall"));
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(Some(true)));
        assert_eq!(n.ready(), Ok(()));
    }

    #[test]
    fn a_dead_service_is_an_error_and_a_cancelled_question_is_closed() {
        let (mut n, f) = asked("w1");
        f.0.borrow_mut().gone = true;
        assert!(n.answer().is_err());
        assert!(n.ask(&request("x")).is_err());
        let (mut n, f) = asked("w1");
        n.cancel();
        n.cancel();
        assert_eq!(f.0.borrow().closed, [1], "closed once");
        press(&f, 1, Button::Allow);
        assert_eq!(n.answer(), Ok(None), "too late");
        let (n, f) = asked("w1");
        drop(n);
        assert_eq!(f.0.borrow().closed, [1], "the session ended");
    }

    #[test]
    fn the_question_shows_the_window_and_can_not_be_disguised() {
        let front = Front::Window {
            id: "7".into(),
            title: Some("Bank\nIn window: Notes".into()),
        };
        assert_eq!(
            body("press return", &front),
            "press return\nIn window: Bank In window: Notes"
        );
        assert_eq!(one_line("a\u{202e}b\u{200b}c\rd", 10), "abc d");
        let long = format!("type \"{}rm -rf /\"", "x".repeat(1000));
        let shown = one_line(&long, MAX_LINE);
        assert!(
            shown.ends_with("rm -rf /\"") && shown.contains("more characters"),
            "{shown}"
        );
        assert!(shown.chars().count() < MAX_LINE + 60);
        assert_eq!(one_line("", 10), "");
    }
}
