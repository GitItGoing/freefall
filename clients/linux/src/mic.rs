//! `--voice`: the request is spoken. The desktop's own recorder (`parec`,
//! `pw-record` or `arecord`) writes the format the brain takes, PCM16 24 kHz
//! mono, to a pipe; Enter ends the recording. With one of the three on every
//! desktop there is no sound library to link. The idea of a spoken request
//! comes from elyesghazel's public #559.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Heard, Voice};

use crate::launcher::keep_secrets;

/// How long a recorder may stay silent (no data at all, not a quiet room)
/// before it counts as broken: the desktop may be asking for permission.
const NO_DATA: Duration = Duration::from_secs(12);
/// Recorders in the order tried, with what makes them write raw samples.
const RECORDERS: [(&str, &[&str]); 3] = [
    (
        "parec",
        &[
            "--raw",
            "--format=s16le",
            "--rate=24000",
            "--channels=1",
            "--latency-msec=40",
            "--client-name=Freefall",
        ],
    ),
    (
        "pw-record",
        &["--raw", "--format=s16", "--rate=24000", "--channels=1", "-"],
    ),
    (
        "arecord",
        &["-q", "-t", "raw", "-f", "S16_LE", "-r", "24000", "-c", "1"],
    ),
];
const NO_RECORDER: &str = "--voice needs a sound recorder: install pulseaudio-utils (parec), pipewire (pw-record) or \
     alsa-utils (arecord)";

/// One recorder that could be started.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorder {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// The recorders on this computer. An older pw-record has no `--raw` and
/// would write a file header into the sound, so its help is asked first.
pub fn recorders(path: &std::ffi::OsStr) -> Vec<Recorder> {
    RECORDERS
        .iter()
        .filter_map(|(name, args)| {
            let program = std::env::split_paths(path)
                .filter(|d| d.is_absolute())
                .map(|d| d.join(name))
                .find(|p| p.is_file())?;
            if *name == "pw-record" {
                let help = Command::new(&program)
                    .arg("--help")
                    .stdin(Stdio::null())
                    .output()
                    .ok()?;
                let text = [help.stdout, help.stderr].concat();
                if !String::from_utf8_lossy(&text).contains("--raw") {
                    return None;
                }
            }
            Some(Recorder {
                program,
                args: args.iter().map(|a| a.to_string()).collect(),
            })
        })
        .collect()
}

struct Running {
    child: Child,
    name: String,
    rx: Receiver<Vec<u8>>,
    since: Instant,
    any: bool,
}

pub struct Microphone {
    /// Not tried yet, the next one last.
    left: Vec<Recorder>,
    running: Option<Running>,
    /// Answers once: the user pressed Enter (true), or stdin ended (false).
    enter: Box<dyn FnMut() -> Option<bool>>,
    no_data: Duration,
}

impl Microphone {
    pub fn new(mut found: Vec<Recorder>, enter: Box<dyn FnMut() -> Option<bool>>) -> Result<Microphone, String> {
        if found.is_empty() {
            return Err(NO_RECORDER.into());
        }
        found.reverse();
        Ok(Microphone {
            left: found,
            running: None,
            enter,
            no_data: NO_DATA,
        })
    }

    /// The microphone of a run in a terminal. Refused without one: nobody
    /// could end the recording.
    pub fn terminal() -> Result<Microphone, String> {
        if !std::io::stdin().is_terminal() {
            return Err("--voice needs a terminal: you press Enter there when you are done speaking".into());
        }
        let mut answer: Option<Receiver<bool>> = None;
        let enter = move || {
            // Started with the recording, after the consent questions read
            // their own lines from the same terminal.
            let rx = answer.get_or_insert_with(|| {
                let (tx, rx) = channel();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let _ = tx.send(std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0));
                });
                rx
            });
            rx.try_recv().ok()
        };
        Microphone::new(
            recorders(&std::env::var_os("PATH").unwrap_or_default()),
            Box::new(enter),
        )
    }

    fn stop(&mut self) {
        if let Some(mut r) = self.running.take() {
            let _ = r.child.kill();
            let _ = r.child.wait();
        }
    }
}

impl Voice for Microphone {
    fn start(&mut self) -> Result<(), String> {
        let mut why = NO_RECORDER.to_string();
        while let Some(r) = self.left.pop() {
            let name = r.program.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let mut cmd = Command::new(&r.program);
            cmd.args(&r.args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            keep_secrets(&mut cmd);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    why = format!("{name} did not start: {e}");
                    continue;
                }
            };
            let mut out = child.stdout.take().expect("piped");
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = out.read(&mut buf) {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            });
            self.running = Some(Running {
                child,
                name,
                rx,
                since: Instant::now(),
                any: false,
            });
            return Ok(());
        }
        Err(why)
    }

    fn poll(&mut self) -> Result<Heard, String> {
        let done = (self.enter)();
        let r = self.running.as_mut().ok_or("not recording")?;
        let mut pcm = Vec::new();
        let ended = loop {
            match r.rx.try_recv() {
                Ok(chunk) => pcm.extend(chunk),
                Err(TryRecvError::Empty) => break false,
                Err(TryRecvError::Disconnected) => break true,
            }
        };
        r.any |= !pcm.is_empty();
        match done {
            Some(true) => {
                self.stop();
                return Ok(Heard { pcm, done: true });
            }
            Some(false) => {
                self.stop();
                return Err("the terminal went away, so nothing was sent".into());
            }
            None => {}
        }
        if ended {
            let (any, name) = (r.any, r.name.clone());
            self.stop();
            // It never recorded (parec without a sound server): try the next.
            // One that stopped in the middle lost what came after: say so,
            // half a request could mean something else.
            if any {
                return Err(format!("{name} stopped while you were speaking, so nothing was sent"));
            }
            self.start()
                .map_err(|_| format!("{name} can not record on this computer; is there a microphone?"))?;
        } else if !r.any && r.since.elapsed() >= self.no_data {
            let name = r.name.clone();
            self.stop();
            return Err(format!(
                "no sound from {name}: check the microphone in the desktop's sound settings"
            ));
        }
        Ok(Heard { pcm, done: false })
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn sh(script: &str) -> Recorder {
        Recorder {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }
    }

    type Enter = Rc<Cell<Option<bool>>>;

    fn mic(found: Vec<Recorder>) -> (Microphone, Enter) {
        let enter = Enter::default();
        let e = enter.clone();
        let mut m = Microphone::new(found, Box::new(move || e.take())).unwrap();
        m.no_data = Duration::from_millis(400);
        m.start().unwrap();
        (m, enter)
    }

    /// Poll until `n` bytes, the end or an error.
    fn hear(m: &mut Microphone, n: usize) -> Result<Vec<u8>, String> {
        let mut all = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while all.len() < n && Instant::now() < deadline {
            let h = m.poll()?;
            all.extend(h.pcm);
            if h.done {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(all)
    }

    #[test]
    fn enter_ends_the_recording() {
        let (mut m, enter) = mic(vec![sh("printf abcd; sleep 30")]);
        assert_eq!(hear(&mut m, 4).unwrap(), b"abcd");
        let pid = m.running.as_ref().unwrap().child.id();
        enter.set(Some(true));
        assert!(m.poll().unwrap().done);
        assert!(m.running.is_none());
        #[cfg(target_os = "linux")]
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the microphone is off"
        );
        let _ = pid;
        assert!(m.poll().is_err(), "not recording any more");
    }

    #[test]
    fn a_recorder_that_can_not_record_gives_way_to_the_next() {
        let missing = Recorder {
            program: "/nonexistent/parec".into(),
            args: vec![],
        };
        let (mut m, _) = mic(vec![missing, sh("exit 1"), sh("printf ok; sleep 30")]);
        assert_eq!(hear(&mut m, 2).unwrap(), b"ok");
        let (mut m, _) = mic(vec![sh("exit 1")]);
        assert!(hear(&mut m, 1).unwrap_err().contains("is there a microphone"));
        assert!(Microphone::new(vec![], Box::new(|| None)).is_err());
    }

    #[test]
    fn half_a_request_is_never_sent() {
        // Unplugged in the middle.
        let (mut m, _) = mic(vec![sh("printf abcd"), sh("printf other; sleep 30")]);
        let e = hear(&mut m, 100).unwrap_err();
        assert!(e.contains("nothing was sent"), "{e}");
        // The terminal closed.
        let (mut m, enter) = mic(vec![sh("sleep 30")]);
        enter.set(Some(false));
        assert!(m.poll().unwrap_err().contains("nothing was sent"));
        // A device that never delivers.
        let (mut m, _) = mic(vec![sh("sleep 30")]);
        assert!(hear(&mut m, 1).unwrap_err().contains("no sound"));
    }

    #[test]
    fn an_old_pw_record_is_left_out() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("freefall-mic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = |name: &str, script: &str| {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let names = || -> Vec<String> {
            recorders(dir.as_os_str())
                .iter()
                .map(|r| r.program.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        program("pw-record", "echo ' --rate  --format'");
        program("arecord", "true");
        assert_eq!(names(), ["arecord"]);
        program("pw-record", "echo ' -a, --raw  RAW mode'");
        assert_eq!(names(), ["pw-record", "arecord"]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(recorders("".as_ref()).is_empty());
    }
}
