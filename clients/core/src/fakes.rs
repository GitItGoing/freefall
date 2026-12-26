//! Fake OS backends: a fixture frame, a scripted accessibility tree, an input
//! recorder. They run on any OS and never touch the real screen, pointer or
//! keyboard, so the whole client is testable on a Mac.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use crate::backend::{Accessibility, AxAction, Backends, Capture, Confirmer, Frame, Input, Opened};
use crate::picture::Pixels;
use crate::plan::{Held, PlannedEvent};
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, ConfirmRequest, DisplayInfo, Mode};

/// 1280x800 JPEG: white, a blue button-sized block in the middle.
pub const FIXTURE_JPEG: &[u8] = include_bytes!("../fixtures/frame.jpg");
pub const FIXTURE_SIZE: [u32; 2] = [1280, 800];

/// What the next grabs answer.
pub type Pictures = Rc<RefCell<VecDeque<Result<Vec<u8>, String>>>>;

pub struct FakeCapture {
    pub display: DisplayInfo,
    pub windows: Rc<RefCell<Vec<WindowInfo>>>,
    /// The owner the next frames report (Private mode). None = full screen.
    pub owner: Option<TargetBinding>,
    pub grabs: Rc<RefCell<u32>>,
    /// How often the window list was read.
    pub window_lists: Rc<RefCell<u32>>,
    /// Windows the fake reports as password managers (global points).
    pub password_managers: Rc<RefCell<Vec<[f64; 4]>>>,
    /// For which target each read was (Private mode).
    pub vault_targets: Rc<RefCell<Vec<Option<u32>>>>,
    /// How often they were read, and whether they are somewhere else each time.
    pub vault_looks: Rc<RefCell<u32>>,
    pub vaults_move: Rc<RefCell<bool>>,
    /// Every plan `grab` was given, in order.
    pub plans: Rc<RefCell<Vec<CapturePlan>>>,
    /// Password manager windows that open while the next grab runs.
    pub opens_during_grab: Rc<RefCell<Vec<[f64; 4]>>>,
    /// What each grab blacked out (`CapturePlan::hidden_after_grab`).
    pub hidden: Rc<RefCell<Vec<Vec<[f64; 4]>>>>,
    /// The screen as pixels. None: this backend has only JPEGs.
    pub pixels: Rc<RefCell<Option<Pixels>>>,
    /// In order; the fixture once it is empty.
    pub pictures: Pictures,
    pub processor_waits: Rc<RefCell<Option<Duration>>>,
    /// What `drawn` says; a grab sets a yes back to no.
    pub drawn: Rc<RefCell<Option<bool>>>,
}

impl FakeCapture {
    pub fn new() -> Self {
        FakeCapture {
            display: DisplayInfo {
                id: 1,
                width_pt: 1280.0,
                height_pt: 800.0,
                scale: 1.0,
                origin: [0.0, 0.0],
            },
            windows: Rc::default(),
            owner: None,
            grabs: Rc::new(RefCell::new(0)),
            window_lists: Rc::default(),
            password_managers: Rc::default(),
            vault_targets: Rc::default(),
            vault_looks: Rc::default(),
            vaults_move: Rc::default(),
            plans: Rc::default(),
            opens_during_grab: Rc::default(),
            hidden: Rc::default(),
            pixels: Rc::default(),
            processor_waits: Rc::default(),
            pictures: Rc::default(),
            drawn: Rc::new(RefCell::new(Some(false))),
        }
    }
}

impl Default for FakeCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Capture for FakeCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![self.display.clone()]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == self.display.id).then_some([
            self.display.origin[0],
            self.display.origin[1],
            self.display.width_pt,
            self.display.height_pt,
        ])
    }
    fn windows(&self) -> Vec<WindowInfo> {
        *self.window_lists.borrow_mut() += 1;
        self.windows.borrow().clone()
    }
    fn password_manager_windows(&self) -> Vec<[f64; 4]> {
        *self.vault_looks.borrow_mut() += 1;
        if *self.vaults_move.borrow() {
            self.password_managers.borrow_mut().iter_mut().for_each(|v| v[0] += 1.0);
        }
        self.password_managers.borrow().clone()
    }
    fn password_manager_windows_for(&self, target_pid: Option<u32>) -> Vec<[f64; 4]> {
        self.vault_targets.borrow_mut().push(target_pid);
        self.password_manager_windows()
    }
    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        *self.grabs.borrow_mut() += 1;
        if let Some(drawn) = self.drawn.borrow_mut().as_mut() {
            *drawn = false;
        }
        self.plans.borrow_mut().push(plan.clone());
        let opened: Vec<[f64; 4]> = self.opens_during_grab.borrow_mut().drain(..).collect();
        self.password_managers.borrow_mut().extend(opened);
        let hidden = plan.hidden_after_grab(|| self.password_manager_windows_for(plan.target_pid));
        self.hidden.borrow_mut().push(hidden);
        // The fixture stands in for whatever the plan allows; Private-mode
        // frames report the owner the test set.
        let owner = if plan.keep.is_some() { self.owner } else { None };
        let next = self.pictures.borrow_mut().pop_front();
        Ok(Frame {
            jpeg: next.unwrap_or(Ok(FIXTURE_JPEG.to_vec()))?,
            width: FIXTURE_SIZE[0],
            height: FIXTURE_SIZE[1],
            owner,
        })
    }
    fn grab_pixels(
        &mut self,
        display: u32,
        plan: &CapturePlan,
    ) -> Result<Option<(Pixels, Option<TargetBinding>)>, String> {
        let Some(pixels) = self.pixels.borrow().clone() else {
            return Ok(None);
        };
        Ok(Some((pixels, self.grab(display, plan)?.owner)))
    }
    fn processor_waits(&self) -> Option<Duration> {
        *self.processor_waits.borrow()
    }
    fn drawn(&mut self, _limit: Duration) -> Option<bool> {
        *self.drawn.borrow()
    }
}

#[derive(Default)]
pub struct FakeAccessibility {
    pub tree: Rc<RefCell<Vec<AxNode>>>,
    pub acted: Rc<RefCell<Vec<(String, AxAction)>>>,
    pub reads: Rc<RefCell<Vec<TargetBinding>>>,
    /// Every tree read fails with this error while it is set (a timeout, a
    /// dead AT-SPI bus).
    pub fail: Rc<RefCell<Option<String>>>,
    /// How many reads started by `start` may end. None: this backend has no
    /// reads of its own, every one is waited for.
    pub may_end: Rc<RefCell<Option<u32>>>,
    reading: Option<TargetBinding>,
}

impl Accessibility for FakeAccessibility {
    fn start(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> bool {
        assert!(self.reading.is_none(), "one read at a time");
        self.reading = self.may_end.borrow().map(|_| target);
        self.reading.is_some()
    }
    fn finished(&mut self) -> Option<Result<Vec<AxNode>, String>> {
        let target = self.reading?;
        let left = self.may_end.borrow().unwrap_or_default().checked_sub(1)?;
        *self.may_end.borrow_mut() = Some(left);
        self.reading = None;
        Some(self.tree(target, [0.0; 4], [0; 2]))
    }
    fn tree(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.reads.borrow_mut().push(target);
        if let Some(e) = self.fail.borrow().clone() {
            return Err(e);
        }
        Ok(self.tree.borrow().clone())
    }
    fn act(&mut self, _target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        let name = element.title.clone().or(element.label.clone()).unwrap_or_default();
        self.acted.borrow_mut().push((name, action.clone()));
        Ok(match action {
            AxAction::Press => "ax-press",
            AxAction::Focus => "ax-focus",
            AxAction::Insert(_) => "ax-insert",
        })
    }
}

/// Records what would be posted and what the agent would hold. `fail_after`
/// makes the next post stop after that many events, like a SendInput call
/// that Windows cuts short; the fake then releases, as a real backend must.
#[derive(Default)]
pub struct FakeInput {
    pub posted: Rc<RefCell<Vec<(Mode, PlannedEvent)>>>,
    pub held: Rc<RefCell<Held>>,
    /// Every release, with what it let go of.
    pub released: Rc<RefCell<Vec<Vec<String>>>>,
    pub fail_after: Rc<RefCell<Option<usize>>>,
    /// Every `open` that worked: `Notes` is the only app there is.
    pub opened: Rc<RefCell<Vec<String>>>,
}

impl Input for FakeInput {
    fn open(&mut self, name: &str) -> Result<Opened, String> {
        if name != "Notes" {
            return Err("open_not_found".into());
        }
        self.opened.borrow_mut().push(name.into());
        Ok(Opened {
            kind: "app",
            name: name.into(),
        })
    }
    fn name(&self) -> &'static str {
        "fake"
    }
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        assert!(
            !mode.posts_nothing(),
            "dry-run and guide must never reach an input backend"
        );
        let cut = self.fail_after.borrow_mut().take();
        for e in events.iter().take(cut.unwrap_or(usize::MAX)) {
            self.posted.borrow_mut().push((mode, e.clone()));
            self.held.borrow_mut().apply(e);
        }
        if cut.is_some_and(|n| n < events.len()) {
            self.release_all()?;
            return Err("input: blocked part way (fake)".into());
        }
        Ok(if mode == Mode::Background && target.is_some() {
            "pid-events"
        } else {
            "hid-events"
        })
    }
    fn held(&self) -> Vec<String> {
        self.held.borrow().names()
    }
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        let ups = self.held.borrow().release_events();
        self.release_with(ups)
    }
    fn let_go(&mut self) -> Result<Vec<String>, String> {
        let ups = self.held.borrow().let_go_events();
        self.release_with(ups)
    }
}

impl FakeInput {
    fn release_with(&mut self, ups: Vec<PlannedEvent>) -> Result<Vec<String>, String> {
        let names = self.held.borrow().names();
        let mode = self.posted.borrow().last().map(|(m, _)| *m).unwrap_or(Mode::Drive);
        self.posted.borrow_mut().extend(ups.into_iter().map(|e| (mode, e)));
        self.held.borrow_mut().clear();
        self.released.borrow_mut().push(names.clone());
        Ok(names)
    }
}

#[derive(Default, Clone)]
pub struct FakeProbe {
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
}

impl ProcessProbe for FakeProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        self.alive.borrow().get(&pid).copied()
    }
}

/// A user who answers when the test says so.
#[derive(Default, Clone)]
pub struct FakeConfirmer {
    pub asked: Rc<RefCell<Vec<ConfirmRequest>>>,
    /// The next answer; None: still reading.
    pub answer: Rc<RefCell<Option<Result<bool, String>>>>,
    /// Asking fails with this (no notification service).
    pub cannot_ask: Rc<RefCell<Option<String>>>,
    pub cancelled: Rc<RefCell<u32>>,
}

impl Confirmer for FakeConfirmer {
    fn ask(&mut self, question: &ConfirmRequest) -> Result<(), String> {
        if let Some(e) = self.cannot_ask.borrow().clone() {
            return Err(e);
        }
        self.asked.borrow_mut().push(question.clone());
        Ok(())
    }
    fn answer(&mut self) -> Result<Option<bool>, String> {
        self.answer.borrow_mut().take().transpose()
    }
    fn cancel(&mut self) {
        *self.cancelled.borrow_mut() += 1;
    }
}

/// Handles to inspect the fakes after they are boxed into `Backends`.
pub struct FakeHandles {
    pub grabs: Rc<RefCell<u32>>,
    pub windows: Rc<RefCell<Vec<WindowInfo>>>,
    pub window_lists: Rc<RefCell<u32>>,
    pub tree: Rc<RefCell<Vec<AxNode>>>,
    pub acted: Rc<RefCell<Vec<(String, AxAction)>>>,
    pub ax_reads: Rc<RefCell<Vec<TargetBinding>>>,
    pub ax_fail: Rc<RefCell<Option<String>>>,
    pub ax_may_end: Rc<RefCell<Option<u32>>>,
    pub opened: Rc<RefCell<Vec<String>>>,
    pub posted: Rc<RefCell<Vec<(Mode, PlannedEvent)>>>,
    pub held: Rc<RefCell<Held>>,
    pub released: Rc<RefCell<Vec<Vec<String>>>>,
    pub fail_after: Rc<RefCell<Option<usize>>>,
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
    pub password_managers: Rc<RefCell<Vec<[f64; 4]>>>,
    pub vault_targets: Rc<RefCell<Vec<Option<u32>>>>,
    pub vault_looks: Rc<RefCell<u32>>,
    pub vaults_move: Rc<RefCell<bool>>,
    pub plans: Rc<RefCell<Vec<CapturePlan>>>,
    pub opens_during_grab: Rc<RefCell<Vec<[f64; 4]>>>,
    pub hidden: Rc<RefCell<Vec<Vec<[f64; 4]>>>>,
    pub pixels: Rc<RefCell<Option<Pixels>>>,
    pub pictures: Pictures,
    pub processor_waits: Rc<RefCell<Option<Duration>>>,
    pub drawn: Rc<RefCell<Option<bool>>>,
}

/// Fake backends. `target` makes the fake capture report frames from that
/// app instance and lists one window for it; it is also alive in the probe.
pub fn backends(target: Option<TargetBinding>) -> (Backends, FakeHandles) {
    let mut capture = FakeCapture::new();
    let probe = FakeProbe::default();
    if let Some(t) = target {
        capture.owner = Some(t);
        capture.windows.borrow_mut().push(WindowInfo {
            owner: t,
            rect: [100.0, 100.0, 800.0, 500.0],
            on_screen: true,
        });
        probe.alive.borrow_mut().insert(t.pid, t.start_time);
    }
    let ax = FakeAccessibility::default();
    let input = FakeInput::default();
    let handles = FakeHandles {
        grabs: capture.grabs.clone(),
        windows: capture.windows.clone(),
        window_lists: capture.window_lists.clone(),
        tree: ax.tree.clone(),
        acted: ax.acted.clone(),
        ax_reads: ax.reads.clone(),
        ax_fail: ax.fail.clone(),
        ax_may_end: ax.may_end.clone(),
        opened: input.opened.clone(),
        posted: input.posted.clone(),
        held: input.held.clone(),
        released: input.released.clone(),
        fail_after: input.fail_after.clone(),
        alive: probe.alive.clone(),
        password_managers: capture.password_managers.clone(),
        vault_targets: capture.vault_targets.clone(),
        vault_looks: capture.vault_looks.clone(),
        vaults_move: capture.vaults_move.clone(),
        plans: capture.plans.clone(),
        opens_during_grab: capture.opens_during_grab.clone(),
        hidden: capture.hidden.clone(),
        pixels: capture.pixels.clone(),
        pictures: capture.pictures.clone(),
        processor_waits: capture.processor_waits.clone(),
        drawn: capture.drawn.clone(),
    };
    (
        Backends {
            capture: Box::new(capture),
            ax: Box::new(ax),
            input: Box::new(input),
            probe: Box::new(probe),
        },
        handles,
    )
}
