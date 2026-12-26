//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use std::time::Duration;

use crate::picture::Pixels;
use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, ConfirmRequest, DisplayInfo, Mode};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
}

/// The last picture and its JPEG: a screen that did not change is not encoded
/// again. The picture is the one that is sent, after masking.
pub struct LastJpeg<P>(Option<(P, Vec<u8>)>);

impl<P> Default for LastJpeg<P> {
    fn default() -> Self {
        LastJpeg(None)
    }
}

impl<P: PartialEq> LastJpeg<P> {
    pub fn of(&mut self, picture: P, encode: impl FnOnce(&P) -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
        if let Some((last, jpeg)) = &self.0
            && *last == picture
        {
            return Ok(jpeg.clone());
        }
        let jpeg = encode(&picture)?;
        self.0 = Some((picture, jpeg.clone()));
        Ok(jpeg)
    }
}

pub trait Capture {
    /// Re-read the display layout before bounds are used for a frame
    /// (#748). Default: no-op for backends that already read live
    /// coordinates (X11) or cannot change (portal snapshots). The session
    /// calls this at the top of every capture cycle.
    fn refresh(&mut self) {}
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// The same windows, topmost first, to find the monitor the target is on:
    /// also one that `windows` does not count as on screen before it is drawn.
    fn placed_windows(&self) -> Vec<WindowInfo> {
        self.windows()
    }
    /// On-screen windows of password managers (`privacy::is_password_manager`),
    /// `[x, y, w, h]` in global points: `grab` blacks them out when the plan
    /// lists them. Default: none, for a backend that cannot list windows
    /// (the Wayland portal hands over finished frames).
    fn password_manager_windows(&self) -> Vec<[f64; 4]> {
        Vec::new()
    }
    /// The same for a frame of only `target_pid`'s windows (Private mode): what
    /// other apps have in front of its vaults hides nothing there.
    fn password_manager_windows_for(&self, _target_pid: Option<u32>) -> Vec<[f64; 4]> {
        self.password_manager_windows()
    }
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set,
    /// with `plan.hide` blacked out (`privacy::black_out`) before encoding.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
    /// The same picture before its JPEG, with the same areas blacked out, and
    /// its owner. None: this backend has only JPEGs, or it does not fit in one
    /// message; the session then stays with `grab`.
    fn grab_pixels(
        &mut self,
        _display: u32,
        _plan: &CapturePlan,
    ) -> Result<Option<(Pixels, Option<TargetBinding>)>, String> {
        Ok(None)
    }
    /// Whether anything was drawn on the screen since the last grab, waiting
    /// up to `limit` for it (zero: only looks). A hint for when to take the
    /// next picture: a blinking cursor counts too. None: this backend cannot
    /// tell, so ask the pictures.
    fn drawn(&mut self, _limit: Duration) -> Option<bool> {
        None
    }
    /// For how long, since the computer started, some program has had to wait
    /// for a free processor. None: the system does not say.
    fn processor_waits(&self) -> Option<Duration> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Read the tree as `tree` does, without holding up the session, which
    /// takes it from `finished`. One read at a time. False: this backend can
    /// not, and the session waits for `tree`.
    fn start(&mut self, _target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> bool {
        false
    }
    /// The tree of the read that `start` began, once it is there.
    fn finished(&mut self) -> Option<Result<Vec<AxNode>, String>> {
        None
    }
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
}

/// Asks the user the model's questions (`confirm.request`). The session has at
/// most one question open and closes it at its deadline. Without a confirmer
/// the answer is always no.
pub trait Confirmer {
    /// Show the question. Never waits for the answer.
    fn ask(&mut self, question: &ConfirmRequest) -> Result<(), String>;
    /// The answer to the open question, once there is one.
    fn answer(&mut self) -> Result<Option<bool>, String>;
    /// The question is over (answered elsewhere, stopped, timed out): take it
    /// off the screen; an answer after this counts for nothing.
    fn cancel(&mut self);
}

/// What `Input::open` opened: `observed.open` and `observed.opened_app`.
#[derive(Debug, Clone, PartialEq)]
pub struct Opened {
    /// app, folder, url or draft (docs/PROTOCOL.md).
    pub kind: &'static str,
    /// The name the user sees.
    pub name: String,
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post events. Background mode delivers to `target` only (no pointer
    /// takeover); drive mode posts system input. Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String>;
    /// Start an app or a web site by name, without keys or the pointer (drive
    /// mode only). `open_not_found` when nothing has that name.
    fn open(&mut self, _name: &str) -> Result<Opened, String> {
        Err("bad_command: this client cannot open apps or folders yet".into())
    }
    /// The pointer in global points, where the backend knows it.
    fn pointer(&mut self) -> Option<[f64; 2]> {
        None
    }
    /// Keys and buttons the agent holds down now (`plan::Held::names`). A
    /// backend that posts system input tracks them, leaves them out of its
    /// "user holds a modifier" check, and lets go of them in `release_all`.
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    /// Let go of everything the agent holds; returns what was released. The
    /// session calls it on Esc twice, user takeover, a failed post, `release
    /// all` and exit. A backend whose post fails part way through also
    /// releases before returning the error.
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Let go as a stop does (Esc twice, takeover, a failed post, exit): a
    /// held mouse button first goes back to where it went down
    /// (`Held::let_go_events`), so the control it was dragged onto does not
    /// fire. Backends that hold a button override it.
    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_all()
    }
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_picture_that_changed_is_encoded() {
        let (mut last, mut encoded) = (LastJpeg::default(), 0);
        let mut of = |picture: &[u8], works: bool| {
            last.of(picture.to_vec(), |p| {
                encoded += 1;
                if works { Ok(p.to_vec()) } else { Err("jpeg".into()) }
            })
        };
        assert_eq!(of(&[1], true), Ok(vec![1]));
        assert_eq!(of(&[1], true), Ok(vec![1]));
        assert_eq!(of(&[2], false), Err("jpeg".into()));
        assert_eq!(of(&[2], true), Ok(vec![2]), "a failed one is not kept");
        assert_eq!(of(&[1], true), Ok(vec![1]), "back to an older picture");
        assert_eq!(encoded, 4);
    }
}
