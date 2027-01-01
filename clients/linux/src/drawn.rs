//! Tells at once when something was drawn on an X11 screen (the Damage
//! extension on the root window), so that whoever waits for an app to show an
//! action need not take pictures to find out. Only a hint for when to look:
//! what changed is what the pixels say.
//!
//! A Private frame is read from the windows of one app, and what such a window
//! draws behind others may never reach the screen: `follow` watches it too.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection as _, RequestConnection as _, SequenceNumber};
use x11rb::protocol::Event;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

struct Seen {
    /// Whether anything was drawn since `reset`. None: the server is gone.
    drawn: Option<bool>,
    /// When the first of it was.
    at: Instant,
    /// The request that `reset` sent: a report from before it is an old one.
    since: SequenceNumber,
}

type State = (Mutex<Seen>, Condvar);

pub struct Drawn {
    /// Its own connection: its thread takes every event that comes there.
    conn: Arc<RustConnection>,
    damage: u32,
    /// The windows of the app that is shared, and the Damage of each.
    followed: Vec<(Window, u32)>,
    state: Arc<State>,
}

fn lock(state: &State) -> MutexGuard<'_, Seen> {
    state.0.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drawn {
    /// `display`: None is the one that $DISPLAY names. None: this server
    /// cannot tell. Counts as drawn until the first `reset`.
    pub fn watch(display: Option<&str>) -> Option<Drawn> {
        let (conn, screen) = RustConnection::connect(display).ok()?;
        conn.extension_information(damage::X11_EXTENSION_NAME).ok()??;
        conn.damage_query_version(1, 1).ok()?.reply().ok()?;
        let (root, damage) = (conn.setup().roots[screen].root, conn.generate_id().ok()?);
        // One event for the first drawing after each `reset`, however much
        // follows: a video costs nothing here.
        let level = damage::ReportLevel::NON_EMPTY;
        conn.damage_create(damage, root, level).ok()?.check().ok()?;
        let seen = Seen {
            drawn: Some(true),
            at: Instant::now(),
            since: 0,
        };
        let (conn, state) = (Arc::new(conn), Arc::new((Mutex::new(seen), Condvar::new())));
        let (events, tell) = (conn.clone(), state.clone());
        std::thread::Builder::new()
            .name("freefall-drawn".into())
            .spawn(move || {
                loop {
                    let event = events.wait_for_event_with_sequence();
                    let mut seen = lock(&tell);
                    match event {
                        Ok((Event::DamageNotify(_), at)) if at >= seen.since => {
                            if seen.drawn == Some(false) {
                                seen.at = Instant::now();
                            }
                            seen.drawn = Some(true);
                        }
                        Ok(_) => continue,
                        Err(_) => seen.drawn = None,
                    }
                    tell.1.notify_all();
                    if seen.drawn.is_none() {
                        return;
                    }
                }
            })
            .ok()?;
        Some(Drawn {
            conn,
            damage,
            followed: Vec::new(),
            state,
        })
    }

    /// Before `reset`: these windows count too, and no others besides the screen.
    /// One that is gone answers with an error, which the thread above skips.
    pub fn follow(&mut self, windows: &[Window]) {
        let conn = &self.conn;
        self.followed.retain(|(w, damage)| {
            let still = windows.contains(w);
            if !still {
                let _ = conn.damage_destroy(*damage);
            }
            still
        });
        for w in windows {
            if self.followed.iter().all(|(known, _)| known != w)
                && let Ok(damage) = conn.generate_id()
                && conn.damage_create(damage, *w, damage::ReportLevel::NON_EMPTY).is_ok()
            {
                self.followed.push((*w, damage));
            }
        }
    }

    /// Before a picture is taken. Whatever is drawn after this counts, and
    /// whatever was drawn before it is in the picture.
    pub fn reset(&self) {
        let mut seen = lock(&self.state); // no report is read between the two
        let empty = |damage| self.conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
        let mut since = None;
        for (_, damage) in &self.followed {
            since = since.or(empty(*damage).ok().map(|asked| asked.sequence_number()));
        }
        let emptied = empty(self.damage);
        if let (Ok(asked), Some(drawn)) = (&emptied, seen.drawn.as_mut()) {
            // From the first on: each of them reports only once.
            (*drawn, seen.since) = (false, since.unwrap_or(asked.sequence_number()));
        }
        drop(seen);
        // The server did it before it takes the picture for another connection.
        if !emptied.is_ok_and(|asked| asked.check().is_ok()) {
            lock(&self.state).drawn = None;
        }
    }

    /// When the first drawing since `reset` was, if there was one.
    pub fn first(&self) -> Option<Instant> {
        let seen = lock(&self.state);
        (seen.drawn == Some(true)).then_some(seen.at)
    }

    /// Whether anything was drawn since `reset`, waiting up to `limit` for it.
    pub fn wait(&self, limit: Duration) -> Option<bool> {
        let still = |seen: &mut Seen| seen.drawn == Some(false);
        let waited = self.state.1.wait_timeout_while(lock(&self.state), limit, still);
        waited.unwrap_or_else(PoisonError::into_inner).0.drawn
    }
}

impl Drop for Drawn {
    fn drop(&mut self) {
        // Closes the connection from the server's side, which ends the thread.
        let _ = self.conn.kill_client(self.damage);
        let _ = self.conn.flush();
    }
}
