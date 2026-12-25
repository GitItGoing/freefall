//! The AT-SPI bus over zbus (Linux only): the registry's applications, the
//! pid behind each connection, and per-object Accessible, Component, Text,
//! Action and EditableText calls. The walk rules live in `atspi`.
//!
//! The Xvfb end-to-end tests exercise it against at-spi2-core and a GTK app.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use zbus::blocking::Connection;
use zbus::export::futures_core::Stream;
use zbus::message::Type as Kind;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type, Value};
use zbus::{Message, MessageStream};

use crate::atspi::{Inside, MAX_TEXT, NodeInfo, ObjRef, Source, Want, press_action_index};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const APPLICATION: &str = "org.a11y.atspi.Application";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE: &str = "org.a11y.atspi.EditableText";
const ACTION: &str = "org.a11y.atspi.Action";
/// ATSPI_COORD_TYPE_SCREEN.
const COORD_SCREEN: u32 = 0;
/// A busy application must not stall the client.
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);
/// Calls under way at the same time: the app always has the next one there,
/// and no bus's limit on open calls is near.
const WINDOW: usize = 64;
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("at-spi: {err}")
}

/// The length AT-SPI's EditableText.InsertText counts for `text`. The spec
/// says UTF-8 bytes and GTK follows that. Qt's bridge passes the length to
/// QString instead, so it counts UTF-16 code units and a byte length can
/// read past the end of the string (inserting NULs or crashing the app).
fn insert_length(toolkit: &str, text: &str) -> Result<i32, String> {
    let count = if toolkit.eq_ignore_ascii_case("qt") {
        text.encode_utf16().count()
    } else {
        text.len()
    };
    i32::try_from(count).map_err(|_| "bad_command: text too long".into())
}

/// Wakes the thread that waits in [`DbusSource::ask`].
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// One method call to `o`, not sent yet.
fn call<B>(o: &ObjRef, iface: &str, method: &str, body: &B) -> zbus::Result<Message>
where
    B: Serialize + DynamicType,
{
    Message::method_call(o.path.as_str(), method)?
        .destination(o.bus.as_str())?
        .interface(iface)?
        .build(body)
}

fn property(o: &ObjRef, name: &str) -> zbus::Result<Message> {
    call(o, PROPERTIES, "Get", &(ACCESSIBLE, name))
}

fn value<R: DeserializeOwned + Type>(answer: Option<Message>) -> Option<R> {
    answer?.body().deserialize().ok()
}

fn text_of(answer: Option<Message>) -> String {
    value::<OwnedValue>(answer)
        .and_then(|v| String::try_from(v).ok())
        .unwrap_or_default()
}

fn refs(kids: Vec<(String, OwnedObjectPath)>) -> Vec<ObjRef> {
    kids.into_iter()
        .map(|(bus, path)| ObjRef {
            bus,
            path: path.as_str().to_string(),
        })
        .collect()
}

/// Clones share the connection, so one can read on another thread.
#[derive(Clone)]
pub struct DbusSource {
    conn: Connection,
}

impl DbusSource {
    /// Connect to the accessibility bus (its address comes from the session
    /// bus), turning toolkit accessibility on for apps that wait for it.
    /// Called for Private mode only (an element table of the bound target): a
    /// full-screen session never connects, so it never switches it on.
    pub fn connect() -> Result<DbusSource, String> {
        let session = Connection::session().map_err(e)?;
        // org.a11y.Status.IsEnabled = true: GTK4 and Qt only expose their
        // trees once an assistive technology is announced. Best effort.
        let _ = session.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.a11y.Status", "IsEnabled", Value::from(true)),
        );
        let address: String = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .map_err(e)?
            .body()
            .deserialize()
            .map_err(e)?;
        let conn = zbus::blocking::connection::Builder::address(address.as_str())
            .map_err(e)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .map_err(e)?;
        Ok(DbusSource { conn })
    }

    fn call<B, R>(&self, dest: &str, path: &str, iface: &str, method: &str, body: &B) -> Result<R, String>
    where
        B: Serialize + DynamicType,
        R: DeserializeOwned + Type,
    {
        self.conn
            .call_method(Some(dest), path, Some(iface), method, body)
            .map_err(e)?
            .body()
            .deserialize::<R>()
            .map_err(e)
    }

    /// Send all of `calls` and collect the answers, in the order of `calls`:
    /// the app works through them without a round trip for each. None: that
    /// call failed. An error: the app went silent, or the bus is gone.
    fn ask(&self, calls: Vec<zbus::Result<Message>>) -> Result<Vec<Option<Message>>, String> {
        let mut answers = vec![None; calls.len()];
        let mut calls = calls.into_iter().enumerate();
        // Before the first call goes out, so that no answer is missed.
        let mut stream = MessageStream::from(self.conn.inner());
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut waiting = HashMap::new();
        let mut heard = Instant::now();
        loop {
            while waiting.len() < WINDOW
                && let Some((i, call)) = calls.next()
            {
                let Ok(call) = call else { continue };
                waiting.insert(call.primary_header().serial_num(), i);
                self.conn.send(&call).map_err(e)?;
            }
            if waiting.is_empty() {
                return Ok(answers);
            }
            match Pin::new(&mut stream).poll_next(&mut Context::from_waker(&waker)) {
                Poll::Ready(Some(Ok(m))) => {
                    let Some(i) = m.header().reply_serial().and_then(|s| waiting.remove(&s)) else {
                        continue; // another thread's
                    };
                    heard = Instant::now();
                    answers[i] = (m.message_type() == Kind::MethodReturn).then_some(m);
                }
                Poll::Ready(Some(Err(err))) => return Err(e(err)),
                Poll::Ready(None) => return Err(e("the accessibility bus closed the connection")),
                Poll::Pending => match CALL_TIMEOUT.checked_sub(heard.elapsed()) {
                    Some(left) => thread::park_timeout(left),
                    None => return Err(e("the app does not answer")),
                },
            }
        }
    }

    fn prop<T>(&self, dest: &str, path: &str, iface: &str, name: &str) -> Result<T, String>
    where
        T: TryFrom<OwnedValue>,
        T::Error: std::fmt::Display,
    {
        let v: OwnedValue = self.call(dest, path, PROPERTIES, "Get", &(iface, name))?;
        T::try_from(v).map_err(e)
    }

    /// Application names for `--private`, with each application's pid.
    pub fn app_names(&mut self) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        for app in self.apps().unwrap_or_default() {
            if let (Some(pid), Some(name)) = (
                self.pid(&app.bus),
                self.prop::<String>(&app.bus, &app.path, ACCESSIBLE, "Name").ok(),
            ) {
                out.push((pid, name));
            }
        }
        out
    }
}

impl Source for DbusSource {
    fn apps(&mut self) -> Result<Vec<ObjRef>, String> {
        let kids: Vec<(String, OwnedObjectPath)> = self.call(REGISTRY, ROOT, ACCESSIBLE, "GetChildren", &())?;
        Ok(refs(kids))
    }

    fn pid(&mut self, bus: &str) -> Option<u32> {
        self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            &(bus,),
        )
        .ok()
    }

    fn states(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<Vec<u32>>>, String> {
        let calls = objs.iter().map(|o| call(o, ACCESSIBLE, "GetState", &()));
        Ok(self.ask(calls.collect())?.into_iter().map(value).collect())
    }

    fn infos(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<NodeInfo>>, String> {
        let calls = objs.iter().flat_map(|o| {
            [
                call(o, ACCESSIBLE, "GetInterfaces", &()),
                call(o, ACCESSIBLE, "GetRole", &()),
                call(o, ACCESSIBLE, "GetRoleName", &()),
                property(o, "Name"),
                property(o, "Description"),
            ]
        });
        let mut answers = self.ask(calls.collect())?.into_iter();
        let mut next = || answers.next().flatten();
        Ok(objs
            .iter()
            .map(|_| {
                let (interfaces, role, role_name) = (value(next()), value(next()), value(next()));
                let (name, description) = (text_of(next()), text_of(next()));
                Some(NodeInfo {
                    role: role?,
                    role_name: role_name?,
                    name,
                    description,
                    interfaces: interfaces?,
                })
            })
            .collect())
    }

    fn insides(&mut self, asks: &[(ObjRef, Want)]) -> Result<Vec<Inside>, String> {
        let mut calls = Vec::new();
        for (o, want) in asks {
            if want.extents {
                calls.push(call(o, COMPONENT, "GetExtents", &(COORD_SCREEN,)));
            }
            if want.children {
                calls.push(call(o, ACCESSIBLE, "GetChildren", &()));
            }
            if want.text {
                calls.push(call(o, TEXT, "GetText", &(0i32, MAX_TEXT)));
            }
        }
        let mut answers = self.ask(calls)?.into_iter();
        let mut next = |asked: bool| if asked { answers.next().flatten() } else { None };
        Ok(asks
            .iter()
            .map(|(_, want)| Inside {
                extents: value::<(i32, i32, i32, i32)>(next(want.extents)).map(|(x, y, w, h)| [x, y, w, h]),
                children: refs(value(next(want.children)).unwrap_or_default()),
                text: value(next(want.text)),
            })
            .collect())
    }

    fn do_action(&mut self, o: &ObjRef, preferred: &[&str]) -> Result<(), String> {
        let actions: Vec<(String, String, String)> = self.call(&o.bus, &o.path, ACTION, "GetActions", &())?;
        if actions.is_empty() {
            return Err("bad_command: the element has no action".into());
        }
        // GetActions lists the names in the desktop's language; GetName(i)
        // is the untranslated one that `preferred` holds (#1142).
        let localized: Vec<String> = actions.iter().map(|a| a.0.clone()).collect();
        let untranslated = |i: i32| -> Option<String> { self.call(&o.bus, &o.path, ACTION, "GetName", &(i,)).ok() };
        // Only a known press-like action: the first action of an unknown
        // element could do anything (delete, expand, open a menu).
        let index = press_action_index(actions.len(), &localized, untranslated, preferred).ok_or(
            "bad_command: the element has no press action (click, press, activate, toggle, jump or open; select, check, uncheck or doDefault on a control)",
        )?;
        let ok: bool = self.call(&o.bus, &o.path, ACTION, "DoAction", &(index,))?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: the action was refused".into())
        }
    }

    fn grab_focus(&mut self, o: &ObjRef) -> Result<(), String> {
        let ok: bool = self.call(&o.bus, &o.path, COMPONENT, "GrabFocus", &())?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: focus was refused".into())
        }
    }

    fn insert_text(&mut self, o: &ObjRef, text: &str) -> Result<(), String> {
        let caret: i32 = self.prop(&o.bus, &o.path, TEXT, "CaretOffset").unwrap_or(-1);
        let position = if caret >= 0 {
            caret
        } else {
            self.prop(&o.bus, &o.path, TEXT, "CharacterCount").unwrap_or(0)
        };
        // ASCII has the same byte, character and UTF-16 count; skip the
        // toolkit lookup unless the text can differ between toolkits.
        let toolkit = if text.is_ascii() {
            String::new()
        } else {
            // Unknown toolkit: a wrong length would cut the text or read past
            // its end, so nothing is typed.
            self.prop::<String>(&o.bus, ROOT, APPLICATION, "ToolkitName")?
        };
        let length = insert_length(&toolkit, text)?;
        let ok: bool = self.call(&o.bus, &o.path, EDITABLE, "InsertText", &(position, text, length))?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: the field refused the text".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_length_uses_bytes_except_for_qt_utf16_units() {
        // GTK and toolkits following the AT-SPI spec count UTF-8 bytes.
        assert_eq!(insert_length("gtk", "Ada"), Ok(3));
        assert_eq!(insert_length("gtk", "café"), Ok(5));
        assert_eq!(insert_length("gtk", " 李明🙂"), Ok(11));
        assert_eq!(insert_length("unknown", "café"), Ok(5));
        // Qt's bridge counts UTF-16 code units (QString length).
        assert_eq!(insert_length("Qt", "Ada"), Ok(3));
        assert_eq!(insert_length("Qt", "café"), Ok(4));
        assert_eq!(insert_length("Qt", " 李明🙂"), Ok(5));
    }

    /// A bus of its own, and a program on it that never answers.
    struct Bus {
        daemon: std::process::Child,
        address: String,
        silent: Connection,
    }

    impl Bus {
        fn start() -> Bus {
            use std::io::BufRead;
            let mut daemon = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("dbus-daemon (package dbus)");
            let mut address = String::new();
            let mut out = std::io::BufReader::new(daemon.stdout.take().unwrap());
            out.read_line(&mut address).unwrap();
            let address = address.trim().to_string();
            let silent = Bus::connect(&address);
            Bus {
                daemon,
                address,
                silent,
            }
        }
        fn connect(address: &str) -> Connection {
            let b = zbus::blocking::connection::Builder::address(address).unwrap();
            b.build().unwrap()
        }
        fn source(&self) -> DbusSource {
            DbusSource {
                conn: Bus::connect(&self.address),
            }
        }
        fn silent(&self) -> ObjRef {
            ObjRef {
                bus: self.silent.unique_name().unwrap().to_string(),
                path: "/x".into(),
            }
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    fn has_owner(name: &str) -> zbus::Result<Message> {
        ask_bus("NameHasOwner", name)
    }

    fn ask_bus(method: &str, name: &str) -> zbus::Result<Message> {
        let bus = ObjRef {
            bus: "org.freedesktop.DBus".into(),
            path: "/org/freedesktop/DBus".into(),
        };
        call(&bus, "org.freedesktop.DBus", method, &(name,))
    }

    #[test]
    fn many_calls_at_once_are_answered_in_order() {
        let bus = Bus::start();
        let src = bus.source();
        assert_eq!(src.ask(Vec::new()).unwrap().len(), 0, "nothing asked");
        // Two threads on one connection, each far over the window. Every
        // third call fails: no such name, or one that can not even be sent.
        let read = |src: DbusSource| {
            let ask = |i: usize| match i % 3 {
                0 => has_owner("org.freedesktop.DBus"),
                1 => has_owner("org.nobody.Here"),
                _ if i % 2 == 0 => ask_bus("GetNameOwner", "org.nobody.Here"),
                _ => call(
                    &ObjRef {
                        bus: "::".into(),
                        path: "no path".into(),
                    },
                    ACCESSIBLE,
                    "GetRole",
                    &(),
                ),
            };
            let answers = src.ask((0..WINDOW * 20).map(ask).collect()).unwrap();
            assert_eq!(answers.len(), WINDOW * 20);
            for (i, a) in answers.into_iter().enumerate() {
                let expected = [Some(true), Some(false), None][i % 3];
                assert_eq!(value::<bool>(a), expected, "call {i}");
            }
        };
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| read(src.clone()));
            }
        });
    }

    #[test]
    fn an_app_that_is_gone_or_silent_ends_the_read() {
        let bus = Bus::start();
        let mut src = bus.source();
        let gone = ObjRef {
            bus: ":1.999".into(),
            path: "/x".into(),
        };
        assert_eq!(src.states(std::slice::from_ref(&gone)), Ok(vec![None]));
        assert_eq!(src.infos(&[gone]), Ok(vec![None]));
        // Far more calls than fit at once, and still one timeout for all.
        let asked = Instant::now();
        let read = src.states(&vec![bus.silent(); 500]);
        assert_eq!(read, Err("at-spi: the app does not answer".into()));
        assert!((CALL_TIMEOUT..CALL_TIMEOUT * 2).contains(&asked.elapsed()));
        // Its connection goes on working.
        assert_eq!(value(src.ask(vec![has_owner("a.b")]).unwrap().remove(0)), Some(false));
    }

    #[test]
    fn a_bus_that_closes_in_the_middle_ends_the_read_at_once() {
        let mut bus = Bus::start();
        let mut src = bus.source();
        let silent = [bus.silent()];
        let asked = Instant::now();
        let reading = thread::spawn(move || (src.states(&silent), src.states(&silent)));
        thread::sleep(Duration::from_millis(200));
        bus.daemon.kill().unwrap();
        let (during, after) = reading.join().unwrap();
        assert!(during.is_err(), "{during:?}");
        assert!(after.is_err(), "{after:?}");
        assert!(asked.elapsed() < CALL_TIMEOUT, "not waited out: {:?}", asked.elapsed());
    }
}
