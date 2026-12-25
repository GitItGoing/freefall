//! The desktop's side of the model's questions (core `question`): its own
//! notification service (org.freedesktop.Notifications) and, on X11, the
//! window to give the keyboard back to.
//!
//! The question must not need the terminal while there is a notification
//! service: clicking there would move the keyboard focus away from the app.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use freefall_client_core::question::{Button, FrontWindow, Notifier};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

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
            (id, key) if key == "yes" => Some((id, Button::Yes)),
            (id, key) if key == "no" => Some((id, Button::No)),
            _ => None,
        },
        "NotificationClosed" => Some((body.deserialize::<(u32, u32)>().ok()?.0, Button::No)),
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
                    ["yes", "Yes", "no", "No"].as_slice(),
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

impl FrontWindow for X11Windows {
    fn settled_front(&mut self) -> Option<u32> {
        settle(|| self.0.active(), Option::is_some).flatten()
    }

    fn bring_back(&mut self, id: u32) {
        // Wait for it: the next line may type at once.
        if self.0.active() != Some(id) && self.0.activate(id).is_ok() {
            settle(|| self.0.active(), |w| *w == Some(id));
        }
    }
}
