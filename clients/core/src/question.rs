//! The model's questions (`pu(...)`) with Yes and No: as desktop notifications
//! (`Notifier` in the Linux client; the idea comes from beruscoder's public
//! #2850), or in the terminal ([`Terminal`]).
//!
//! Only Yes means yes. Closing the question or no answer in time means no.
//!
//! Answering can take the keyboard from the window that had it, so the answer
//! gives it back where the desktop allows that ([`FrontWindow`]).

use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use crate::backend::Confirmer;
use crate::protocol::ConfirmRequest;

/// A yes sooner than this after the question appeared was a click meant for
/// something else: the question is shown again.
pub const TOO_FAST: Duration = Duration::from_millis(500);

/// The window with the keyboard, on a desktop that says and can change it
/// (X11).
pub trait FrontWindow {
    /// The window with the keyboard, once it stopped changing: a click just
    /// before the question may still be raising one. None: no window has it.
    fn settled_front(&mut self) -> Option<u32>;
    /// Give window `id` the keyboard again, as far as the desktop allows.
    fn bring_back(&mut self, id: u32);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Yes,
    /// No, or the notification was closed.
    No,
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

pub struct Questions {
    notifier: Box<dyn Notifier>,
    windows: Option<Box<dyn FrontWindow>>,
    open: Option<Open>,
    /// The window that had the keyboard when the open question came up.
    window: Option<u32>,
}

const TITLE: &str = "Freefall asks";

impl Questions {
    /// `windows`: None where the answer moves no keyboard focus that Freefall
    /// uses or could give back (Wayland, and every mode but drive).
    pub fn new(notifier: Box<dyn Notifier>, windows: Option<Box<dyn FrontWindow>>) -> Self {
        Questions {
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

impl Confirmer for Questions {
    fn ask(&mut self, r: &ConfirmRequest) -> Result<(), String> {
        self.window = self.windows.as_mut().and_then(|w| w.settled_front());
        self.show(r.summary.clone())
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
        if fast && button == Button::Yes {
            self.show(text)?;
            return Ok(None);
        }
        if let (Some(id), Some(w)) = (self.window.take(), self.windows.as_mut()) {
            w.bring_back(id);
        }
        Ok(Some(button == Button::Yes))
    }

    fn cancel(&mut self) {
        if let Some(open) = self.open.take() {
            self.notifier.close(open.id);
        }
    }
}

/// The session ended: a button pressed later answers nothing.
impl Drop for Questions {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The question in the terminal Freefall runs in, where the desktop has no
/// notifications with buttons.
pub struct Terminal {
    /// Until the first question: the consent questions read the same input.
    input: Option<Box<dyn BufRead + Send>>,
    /// The lines typed since then, and when.
    lines: Option<Receiver<(String, Instant)>>,
    out: Box<dyn Write>,
    id: u32,
}

const TYPE_ANSWER: &str = "Yes or No? Type y or n and Enter: ";

impl Terminal {
    pub fn new() -> Result<Self, String> {
        if !std::io::stdin().is_terminal() {
            return Err("no terminal to ask in".into());
        }
        let input = Box::new(BufReader::new(std::io::stdin()));
        Ok(Terminal::on(input, Box::new(std::io::stderr())))
    }

    fn on(input: Box<dyn BufRead + Send>, out: Box<dyn Write>) -> Self {
        Terminal {
            input: Some(input),
            lines: None,
            out,
            id: 0,
        }
    }

    fn print(&mut self, text: &str) -> Result<(), String> {
        write!(self.out, "{text}")
            .and_then(|()| self.out.flush())
            .map_err(|e| format!("terminal: {e}"))
    }
}

const NO_INPUT: &str = "terminal: it takes no input any more";

impl Notifier for Terminal {
    fn show(&mut self, title: &str, body: &str) -> Result<u32, String> {
        if let Some(input) = self.input.take() {
            let (tx, rx) = channel();
            std::thread::Builder::new()
                .name("freefall-terminal".into())
                .spawn(move || {
                    for line in input.lines().map_while(Result::ok) {
                        if tx.send((line, Instant::now())).is_err() {
                            return;
                        }
                    }
                })
                .map_err(|e| format!("terminal: {e}"))?;
            self.lines = Some(rx);
        }
        // Nothing typed before this question answers it.
        while let Some(lines) = &self.lines {
            match lines.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(NO_INPUT.into()),
            }
        }
        self.print(&format!("\n{title}: {body}\n{TYPE_ANSWER}"))?;
        self.id += 1;
        Ok(self.id)
    }

    fn close(&mut self, _id: u32) {
        let _ = self.print("\nThe question is closed.\n");
    }

    fn pressed(&mut self) -> Result<Vec<(u32, Button, Instant)>, String> {
        let mut out = Vec::new();
        while let Some(lines) = &self.lines {
            match lines.try_recv() {
                Ok((line, at)) => match line.trim().to_lowercase().as_str() {
                    "y" | "yes" => out.push((self.id, Button::Yes, at)),
                    "n" | "no" => out.push((self.id, Button::No, at)),
                    _ => self.print(TYPE_ANSWER)?,
                },
                Err(TryRecvError::Disconnected) if out.is_empty() => return Err(NO_INPUT.into()),
                Err(_) => break,
            }
        }
        Ok(out)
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
        /// The window with the keyboard, and the ones it was given back to.
        front: Option<u32>,
        brought: Vec<u32>,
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

    impl FrontWindow for Fake {
        fn settled_front(&mut self) -> Option<u32> {
            self.0.borrow().front
        }
        fn bring_back(&mut self, id: u32) {
            self.0.borrow_mut().brought.push(id);
        }
    }

    const QUESTION: &str = "Delete the 3 old reports?";

    fn request(summary: &str) -> ConfirmRequest {
        ConfirmRequest {
            confirm_id: "k_1".into(),
            cmd_id: None,
            summary: summary.into(),
            countdown_s: 60.0,
        }
    }

    fn asked(front: Option<u32>) -> (Questions, Fake) {
        let f = Fake::default();
        f.0.borrow_mut().front = front;
        let mut n = Questions::new(Box::new(f.clone()), Some(Box::new(f.clone())));
        n.ask(&request(QUESTION)).unwrap();
        // As if the user had read it.
        n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        (n, f)
    }

    fn press(f: &Fake, id: u32, b: Button) {
        f.0.borrow_mut().pressed.push((id, b, Instant::now()));
    }

    #[test]
    fn only_the_yes_button_of_this_question_means_yes() {
        let (mut n, f) = asked(Some(7));
        assert_eq!(n.answer(), Ok(None), "still reading");
        press(&f, 99, Button::Yes);
        assert_eq!(n.answer(), Ok(None), "another app's notification");
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(Some(true)));
        let (mut n, f) = asked(Some(7));
        press(&f, 1, Button::No);
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(Some(false)), "the first press counts");
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(None), "answered once");
    }

    #[test]
    fn a_yes_before_anyone_could_read_asks_again() {
        let (mut n, f) = asked(Some(7));
        n.open.as_mut().unwrap().shown = Instant::now();
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(None));
        assert_eq!(f.0.borrow().shown, [QUESTION, QUESTION], "shown again");
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(None), "the old one is over");
        n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        press(&f, 2, Button::Yes);
        assert_eq!(n.answer(), Ok(Some(true)));
        assert_eq!(f.0.borrow().brought, [7], "the window from before the question");
        // Read late, after a slow screenshot: it was still pressed too fast.
        let (mut n, f) = asked(Some(7));
        let shown = Instant::now() - 4 * TOO_FAST;
        n.open.as_mut().unwrap().shown = shown;
        f.0.borrow_mut().pressed.push((1, Button::Yes, shown + TOO_FAST / 2));
        assert_eq!(n.answer(), Ok(None));
        assert_eq!(f.0.borrow().shown.len(), 2, "shown again");
        // A no is never too fast.
        let (mut n, f) = asked(Some(7));
        n.open.as_mut().unwrap().shown = Instant::now();
        press(&f, 1, Button::No);
        assert_eq!(n.answer(), Ok(Some(false)));
    }

    #[test]
    fn either_answer_gives_the_keyboard_back_and_never_depends_on_it() {
        for (button, yes) in [(Button::Yes, true), (Button::No, false)] {
            let (mut n, f) = asked(Some(7));
            press(&f, 1, button);
            assert_eq!(n.answer(), Ok(Some(yes)));
            assert_eq!(f.0.borrow().brought, [7]);
            // No window had the keyboard: the question and the answer still work.
            let (mut n, f) = asked(None);
            press(&f, 1, button);
            assert_eq!(n.answer(), Ok(Some(yes)));
            assert!(f.0.borrow().brought.is_empty());
        }
        // A desktop that does not say (Wayland).
        let f = Fake::default();
        let mut n = Questions::new(Box::new(f.clone()), None);
        n.ask(&request(QUESTION)).unwrap();
        n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(Some(true)));
    }

    #[test]
    fn a_dead_service_is_an_error_and_a_cancelled_question_is_closed() {
        let (mut n, f) = asked(Some(7));
        f.0.borrow_mut().gone = true;
        assert!(n.answer().is_err());
        assert!(n.ask(&request("x")).is_err());
        let (mut n, f) = asked(Some(7));
        n.cancel();
        n.cancel();
        assert_eq!(f.0.borrow().closed, [1], "closed once");
        press(&f, 1, Button::Yes);
        assert_eq!(n.answer(), Ok(None), "too late");
        let (n, f) = asked(Some(7));
        drop(n);
        assert_eq!(f.0.borrow().closed, [1], "the session ended");
    }

    #[test]
    fn the_question_is_shown_word_for_word() {
        let long = format!("Send \"{}\" to (all) of <them> & more?", "x".repeat(3000));
        for text in [QUESTION, "日本語? 🙂", long.as_str()] {
            let f = Fake::default();
            let mut n = Questions::new(Box::new(f.clone()), None);
            n.ask(&request(text)).unwrap();
            assert_eq!(f.0.borrow().shown, [text]);
        }
    }

    /// A terminal: what is typed goes in, what is shown comes out.
    fn terminal() -> (std::io::PipeWriter, std::io::PipeReader, Terminal) {
        let (input, keys) = std::io::pipe().unwrap();
        let (screen, out) = std::io::pipe().unwrap();
        let t = Terminal::on(Box::new(BufReader::new(input)), Box::new(out));
        (keys, screen, t)
    }

    fn read(screen: &mut std::io::PipeReader, len: usize) -> String {
        let mut buf = vec![0; len];
        std::io::Read::read_exact(screen, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// The next answer, or an error, within two seconds.
    fn answer(n: &mut Questions) -> Result<Option<bool>, String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match n.answer() {
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                other => return other,
            }
        }
    }

    #[test]
    fn the_terminal_shows_the_question_word_for_word_and_takes_yes_or_no() {
        let (mut keys, mut screen, t) = terminal();
        let f = Fake::default();
        f.0.borrow_mut().front = Some(7);
        let mut n = Questions::new(Box::new(t), Some(Box::new(f.clone())));
        let shown = format!("\nFreefall asks: {QUESTION}\n{TYPE_ANSWER}");
        let read_it = |n: &mut Questions| n.open.as_mut().unwrap().shown = Instant::now() - TOO_FAST;
        for (typed, yes) in [("y\n", true), (" YES \r\n", true), ("n\n", false), ("No\n", false)] {
            n.ask(&request(QUESTION)).unwrap();
            assert_eq!(read(&mut screen, shown.len()), shown);
            read_it(&mut n);
            // Anything else is no answer: it says what is.
            keys.write_all(b"\nmaybe\n\x1b\x1b\nyes please\n").unwrap();
            keys.write_all(typed.as_bytes()).unwrap();
            assert_eq!(answer(&mut n), Ok(Some(yes)), "{typed:?}");
            assert_eq!(read(&mut screen, 4 * TYPE_ANSWER.len()), TYPE_ANSWER.repeat(4));
        }
        assert_eq!(f.0.borrow().brought, [7; 4], "the keyboard goes back");
        // What was typed while no question was open answers nothing, and a yes
        // from before anyone could read asks again.
        keys.write_all(b"y\n").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        n.ask(&request(QUESTION)).unwrap();
        assert_eq!(n.answer(), Ok(None));
        keys.write_all(b"y\n").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(n.answer(), Ok(None));
        assert_eq!(read(&mut screen, 2 * shown.len()), shown.repeat(2));
        // The end of the input is no answer.
        drop(keys);
        assert!(answer(&mut n).is_err());
        assert!(n.ask(&request(QUESTION)).is_err());
    }
}
