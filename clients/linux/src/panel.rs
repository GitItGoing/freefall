//! `--panel`: the client as the Freefall box (`clients/linux/box`) runs it. The
//! box is the window the user types into; it starts this program for a task and
//! talks to it over the pipes a terminal would be, one JSON object per line.
//!
//! To the box: what it asks, pauses on and ends with, each with an `event`.
//! From the box: `{"answer":"yes"}` to a question before the run, `{"add":"..."}`,
//! `{"button":"yes","id":1}` to the model's question, `{"pause":true}` when the
//! user opens the box while the task runs, `{"stop":true}`. When the box goes
//! away its end of the pipe closes, and that stops the run.

use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use freefall_client_core::consent::Ask;
use freefall_client_core::question::{Button, Notifier};
use freefall_client_core::runner::Note;
use freefall_client_core::safety::{UserEvent, UserEventKind};
use freefall_client_core::session::Added;
use serde_json::{Value, json};

use crate::monitor::{ChannelMonitor, Signal, SignalTx};

/// Taken out of the arguments before the shared parser sees them.
pub const FLAG: &str = "--panel";

/// How long a question before the run waits for the box before it lets the
/// runner read the brain's socket.
const IDLE_EVERY: Duration = Duration::from_millis(50);

/// The pipe to the box.
#[derive(Clone)]
pub struct Out(Arc<Mutex<Box<dyn Write + Send>>>);

impl Out {
    pub fn new(to: Box<dyn Write + Send>) -> Self {
        Out(Arc::new(Mutex::new(to)))
    }

    pub fn send(&self, message: &Value) {
        let mut to = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(err) = writeln!(to, "{message}").and_then(|()| to.flush()) {
            // The box is gone. Its other pipe says so too, which stops the run.
            eprintln!("note: the Freefall box did not get a message: {err}");
        }
    }

    /// A line a terminal run prints: for the box's log.
    pub fn line(&self, text: &str) {
        self.send(&json!({"event": "line", "text": text}));
    }

    pub fn note(&self, note: &Note) {
        self.send(&match note {
            Note::Connected {
                recipients,
                missing_key,
            } => {
                json!({"event": "connected", "recipients": recipients, "missing_key": missing_key})
            }
            Note::Working => json!({"event": "working"}),
            Note::Paused => json!({"event": "paused"}),
            Note::Ended {
                said,
                result,
                error,
                stopped,
            } => {
                json!({"event": "ended", "said": said, "result": result, "brain_error": error, "stopped": stopped})
            }
        });
    }

    /// The last message: why the run failed, or null.
    pub fn exit(&self, error: Option<&str>) {
        self.send(&json!({"event": "exit", "error": error}));
    }
}

/// What the user does in the box, sorted for the parts of a run that wait for it.
pub struct Panel {
    pub out: Out,
    answers: Receiver<String>,
    added: Receiver<String>,
    pressed: Receiver<(u32, Button, Instant)>,
    monitor: ChannelMonitor,
}

/// A run's hooks, each from the box.
pub struct Parts {
    pub drive: Ask,
    pub share: Ask,
    pub added: Added,
    pub questions: Box<dyn Notifier>,
    pub monitor: ChannelMonitor,
}

struct Senders {
    answers: Sender<String>,
    added: Sender<String>,
    pressed: Sender<(u32, Button, Instant)>,
    signals: SignalTx,
    start: Instant,
}

impl Senders {
    /// One line from the box. Err: it makes no sense.
    fn take(&self, line: &str) -> Result<(), String> {
        let message: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        // A part of the run that is over no longer listens, which is no error.
        if let Some(answer) = message["answer"].as_str() {
            let _ = self.answers.send(answer.into());
        } else if let Some(text) = message["add"].as_str() {
            let _ = self.added.send(text.into());
        } else if let (Some(button), Some(id)) = (message["button"].as_str(), message["id"].as_u64()) {
            let button = if button == "yes" { Button::Yes } else { Button::No };
            let id = u32::try_from(id).map_err(|e| e.to_string())?;
            let _ = self.pressed.send((id, button, Instant::now()));
        } else if message["pause"] == true {
            // What a click next to the box is: the user takes over.
            let click = UserEvent {
                kind: UserEventKind::MouseDown,
                tag: 0,
                t: self.start.elapsed().as_secs_f64(),
            };
            let _ = self.signals.send(Signal::User(click));
        } else if message["stop"] == true {
            let _ = self.signals.send(Signal::Stop);
        } else {
            return Err("unknown message".into());
        }
        Ok(())
    }
}

impl Panel {
    /// Listen to the box on a thread of its own. At the end of its input every
    /// channel closes: a question gets no answer, and the run stops.
    pub fn start(input: Box<dyn BufRead + Send>, out: Out) -> Result<Panel, String> {
        let (answers_tx, answers) = channel();
        let (added_tx, added) = channel();
        let (pressed_tx, pressed) = channel();
        let (monitor, signals) = ChannelMonitor::new();
        let to = Senders {
            answers: answers_tx,
            added: added_tx,
            pressed: pressed_tx,
            signals,
            start: Instant::now(),
        };
        std::thread::Builder::new()
            .name("freefall-box".into())
            .spawn(move || {
                for line in input.lines() {
                    match line {
                        Ok(line) => {
                            if let Err(err) = to.take(&line) {
                                eprintln!("note: a message from the Freefall box was not understood: {err}");
                            }
                        }
                        Err(err) => {
                            eprintln!("note: can not hear the Freefall box any more: {err}");
                            return;
                        }
                    }
                }
            })
            .map_err(|err| format!("no thread to hear the Freefall box: {err}"))?;
        Ok(Panel {
            out,
            answers,
            added,
            pressed,
            monitor,
        })
    }

    pub fn parts(self) -> Parts {
        let answers = std::rc::Rc::new(self.answers);
        let (out, added) = (self.out, self.added);
        Parts {
            drive: ask("drive", out.clone(), answers.clone()),
            share: ask("share", out.clone(), answers),
            added: Box::new(move || added.try_recv().ok()),
            questions: Box::new(Shown {
                out,
                pressed: self.pressed,
                last: 0,
            }),
            monitor: self.monitor,
        }
    }
}

fn ask(what: &'static str, out: Out, answers: std::rc::Rc<Receiver<String>>) -> Ask {
    Box::new(move |question, idle| {
        // Nothing from before this question answers it.
        while answers.try_recv().is_ok() {}
        out.send(&json!({"event": "ask", "what": what, "text": question}));
        loop {
            match answers.recv_timeout(IDLE_EVERY) {
                Ok(answer) => return Some(answer),
                Err(RecvTimeoutError::Timeout) => idle(),
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    })
}

/// The model's questions, shown in the box.
struct Shown {
    out: Out,
    pressed: Receiver<(u32, Button, Instant)>,
    last: u32,
}

impl Notifier for Shown {
    fn show(&mut self, _title: &str, body: &str) -> Result<u32, String> {
        self.last += 1;
        self.out
            .send(&json!({"event": "question", "id": self.last, "text": body}));
        Ok(self.last)
    }

    fn close(&mut self, id: u32) {
        self.out.send(&json!({"event": "question_over", "id": id}));
    }

    fn pressed(&mut self) -> Result<Vec<(u32, Button, Instant)>, String> {
        let mut all = Vec::new();
        loop {
            match self.pressed.try_recv() {
                Ok(one) => all.push(one),
                Err(TryRecvError::Empty) => return Ok(all),
                Err(TryRecvError::Disconnected) if all.is_empty() => return Err("the Freefall box was closed".into()),
                Err(TryRecvError::Disconnected) => return Ok(all),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, PipeReader, PipeWriter, pipe};

    /// A panel, the box's pen, and what the box reads.
    fn panel() -> (Parts, PipeWriter, BufReader<PipeReader>) {
        let (from_box, pen) = pipe().unwrap();
        let (read, to_box) = pipe().unwrap();
        let p = Panel::start(Box::new(BufReader::new(from_box)), Out::new(Box::new(to_box))).unwrap();
        (p.parts(), pen, BufReader::new(read))
    }

    fn read(from: &mut BufReader<PipeReader>) -> Value {
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < end, "nothing came");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_question_before_the_run_goes_to_the_box_and_only_a_later_answer_counts() {
        let (mut p, mut pen, mut shown) = panel();
        writeln!(pen, r#"{{"answer":"yes"}}"#).unwrap(); // before any question
        writeln!(pen, r#"{{"add":"mark"}}"#).unwrap();
        assert_eq!(until(|| (p.added)()), "mark"); // so the early yes has arrived
        let mut idle = 0;
        let answer = (p.drive)("Drive mode uses your mouse.", &mut || {
            idle += 1;
            if idle == 2 {
                writeln!(pen, r#"{{"answer":"no"}}"#).unwrap();
            }
        });
        assert_eq!(answer.as_deref(), Some("no"));
        let asked = read(&mut shown);
        assert_eq!(
            (&asked["event"], &asked["what"], &asked["text"]),
            (&json!("ask"), &json!("drive"), &json!("Drive mode uses your mouse."))
        );
    }

    #[test]
    fn a_closed_box_answers_nothing_and_stops_the_run() {
        let (mut p, pen, _shown) = panel();
        drop(pen);
        assert_eq!((p.share)("?", &mut || {}), None);
        assert!(until(|| p.questions.pressed().err()).contains("closed"));
        let events = until(|| Some(p.monitor.drain()).filter(|e| !e.is_empty()));
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [UserEventKind::KeyDown { escape: true }; 2],
            "Esc twice: everything stops"
        );
    }

    #[test]
    fn stop_and_pause_reach_the_run_as_what_the_user_did() {
        let (mut p, mut pen, _shown) = panel();
        writeln!(pen, r#"{{"pause":true}}"#).unwrap();
        let events = until(|| Some(p.monitor.drain()).filter(|e| !e.is_empty()));
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [UserEventKind::MouseDown]
        );
        writeln!(pen, r#"{{"stop":true}}"#).unwrap();
        assert_eq!(until(|| Some(p.monitor.drain()).filter(|e| !e.is_empty())).len(), 2);
    }

    #[test]
    fn the_models_question_is_shown_word_for_word_and_its_button_comes_back() {
        let (mut p, mut pen, mut shown) = panel();
        let id = p.questions.show("Freefall", "Send \"it\" <now>?\nReally?").unwrap();
        let q = read(&mut shown);
        assert_eq!(
            (&q["event"], &q["text"]),
            (&json!("question"), &json!("Send \"it\" <now>?\nReally?"))
        );
        writeln!(pen, r#"{{"button":"yes","id":{id}}}"#).unwrap();
        let (got, button, _) = until(|| p.questions.pressed().unwrap().pop());
        assert_eq!((got, button), (id, Button::Yes));
        p.questions.close(id);
        assert_eq!(read(&mut shown), json!({"event": "question_over", "id": id}));
        assert_eq!(p.questions.show("", "next").unwrap(), id + 1);
    }

    #[test]
    fn a_line_that_makes_no_sense_is_skipped_and_the_next_one_counts() {
        let (mut p, mut pen, _shown) = panel();
        for bad in [
            "",
            "{",
            "[]",
            "{}",
            r#"{"add":5}"#,
            r#"{"button":"yes"}"#,
            r#"{"button":"yes","id":99999999999}"#,
            r#"{"pause":false}"#,
        ] {
            writeln!(pen, "{bad}").unwrap();
        }
        writeln!(pen, "{}", json!({"add": "änd \"quotes\"\nand a line"})).unwrap();
        assert_eq!(until(|| (p.added)()), "änd \"quotes\"\nand a line");
        assert!((p.added)().is_none() && p.monitor.drain().is_empty());
    }

    #[test]
    fn notes_say_what_the_box_shows() {
        let (read_end, to_box) = pipe().unwrap();
        let (out, mut shown) = (Out::new(Box::new(to_box)), BufReader::new(read_end));
        out.note(&Note::Connected {
            recipients: vec!["OpenAI".into()],
            missing_key: None,
        });
        out.note(&Note::Paused);
        out.note(&Note::Ended {
            said: vec![],
            result: Some("ok".into()),
            error: Some("e".into()),
            stopped: false,
        });
        out.exit(Some("no"));
        assert_eq!(
            read(&mut shown),
            json!({"event": "connected", "recipients": ["OpenAI"], "missing_key": null})
        );
        assert_eq!(read(&mut shown), json!({"event": "paused"}));
        assert_eq!(
            read(&mut shown),
            json!({"event": "ended", "said": [], "result": "ok", "brain_error": "e", "stopped": false})
        );
        assert_eq!(read(&mut shown), json!({"event": "exit", "error": "no"}));
    }
}
