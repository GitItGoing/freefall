//! The core's `Accessibility` over AT-SPI: read the bound target's tree, and
//! act on its elements without the pointer (Action, Component.GrabFocus,
//! EditableText). Generic over the D-Bus seam so it is tested on any OS.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, ProcessProbe, SECURE_ROLE, TargetBinding};
use freefall_client_core::protocol::AxElement;

use crate::atspi::{self, Listed, Source};

type Probe = dyn ProcessProbe + Send + Sync;

pub struct AtspiAx<S: Source> {
    pub src: S,
    probe: Arc<Probe>,
    /// Objects behind the last tree read (the session re-reads right before acting).
    listed: Vec<Listed>,
    last_target: Option<TargetBinding>,
    /// The read under way on its own thread ([`Accessibility::start`]).
    reading: Option<Receiver<Result<Vec<AxNode>, String>>>,
}

impl<S: Source> AtspiAx<S> {
    pub fn new(src: S, probe: Box<Probe>) -> Self {
        AtspiAx {
            src,
            probe: probe.into(),
            listed: Vec::new(),
            last_target: None,
            reading: None,
        }
    }
}

impl<S: Source + Clone + Send + 'static> Accessibility for AtspiAx<S> {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        let (roots, listed) = atspi::read_tree(&mut self.src, target, self.probe.as_ref(), region, frame)?;
        self.listed = listed;
        self.last_target = Some(target);
        Ok(roots)
    }

    fn start(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> bool {
        let (mut src, probe) = (self.src.clone(), self.probe.clone());
        let (tx, rx) = channel();
        // Its objects are not kept: `act` uses only those of a `tree` read
        // right before it.
        let read = move || {
            let tree = atspi::read_tree(&mut src, target, probe.as_ref(), region, frame);
            let _ = tx.send(tree.map(|(roots, _)| roots)); // the session may be over
        };
        let started = std::thread::Builder::new().name("freefall-atspi".into()).spawn(read);
        self.reading = started.is_ok().then_some(rx);
        started.is_ok()
    }

    fn finished(&mut self) -> Option<Result<Vec<AxNode>, String>> {
        let read = match self.reading.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("at-spi: reading the elements failed".into()),
            Ok(read) => read,
        };
        self.reading = None;
        Some(read)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        if self.last_target != Some(target) || self.probe.start_time(target.pid) != Some(target.start_time) {
            return Err("stale_target".into());
        }
        let rect = [element.x, element.y, element.w, element.h];
        let found = atspi::find(
            &self.listed,
            &element.role,
            element.title.as_ref(),
            element.label.as_ref(),
            rect,
        )
        .ok_or("stale_target")?;
        let preferred = atspi::press_actions(&found.role);
        let found = found.obj.clone();
        // Pressing a password field focuses it: its own action submits it.
        if element.role == SECURE_ROLE && *action == AxAction::Press {
            return self.src.grab_focus(&found).map(|_| "ax-focus");
        }
        match action {
            AxAction::Press => self.src.do_action(&found, preferred).map(|_| "ax-press"),
            AxAction::Focus => self.src.grab_focus(&found).map(|_| "ax-focus"),
            // Qt's AT-SPI bridge answers EditableText.InsertText with true on
            // objects that have no EditableText at all (KWrite's File menu
            // item, a toolbar button): the text goes nowhere and the planner
            // would be told it was typed. Only an object that lists
            // EditableText gets the call, or one that holds text and says it
            // is editable: Qt Quick fields leave EditableText out before Qt
            // 6.11, and the call does set their text.
            AxAction::Insert(text) => {
                let found = [found];
                let (info, states) = (self.src.infos(&found)?.remove(0), self.src.states(&found)?.remove(0));
                let (Some(info), Some(states)) = (info, states) else {
                    return Err("stale_target".into());
                };
                if info.has("EditableText") || (info.has("Text") && atspi::has_state(&states, atspi::state::EDITABLE)) {
                    self.src.insert_text(&found[0], text).map(|_| "ax-insert")
                } else {
                    Err("bad_command: the element takes no text through accessibility (no EditableText)".into())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atspi::tests::{Alive, FakeBus, obj};
    use freefall_client_core::privacy::element_table;
    use std::collections::HashMap;

    #[test]
    fn acts_on_the_listed_object_and_refuses_stale_ones() {
        let target = TargetBinding { pid: 10, start_time: 7 };
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        let region = [100.0, 100.0, 400.0, 300.0];
        let roots = ax.tree(target, region, [400, 300]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let go = table.iter().find(|e| e.title.as_deref() == Some("Go")).unwrap().clone();
        let name = table
            .iter()
            .find(|e| e.title.as_deref() == Some("Name"))
            .unwrap()
            .clone();
        assert_eq!(ax.act(target, &go, &AxAction::Press), Ok("ax-press"));
        assert_eq!(ax.act(target, &name, &AxAction::Focus), Ok("ax-focus"));
        assert_eq!(ax.act(target, &name, &AxAction::Insert("hi".into())), Ok("ax-insert"));
        assert_eq!(
            ax.src.acted,
            vec![
                ("press".into(), obj(":1.5", "/go")),
                ("focus".into(), obj(":1.5", "/name")),
                ("insert hi".into(), obj(":1.5", "/name"))
            ]
        );
        // A button has no EditableText: typing into it is refused, never
        // reported as typed (Qt answers InsertText with true there).
        assert_eq!(
            ax.act(target, &go, &AxAction::Insert("hi".into())),
            Err("bad_command: the element takes no text through accessibility (no EditableText)".into())
        );
        assert_eq!(ax.src.acted.len(), 3, "no InsertText call for the button");
        // A Qt Quick field before Qt 6.11: Text and the editable state, no
        // EditableText. Text alone (a read-only label) is not enough, nor is
        // the state on something that holds no text.
        let editable = 1 << atspi::state::EDITABLE;
        for (text, state, takes) in [(true, editable, true), (true, 0, false), (false, editable, false)] {
            let (field, .., states, _) = ax.src.nodes.get_mut(&obj(":1.5", "/name")).unwrap();
            field.interfaces.retain(|i| !i.ends_with("Text"));
            if text {
                field.interfaces.push("org.a11y.atspi.Text".into());
            }
            states[0] = states[0] & !editable | state;
            ax.src.acted.clear();
            let done = ax.act(target, &name, &AxAction::Insert("hi".into()));
            assert_eq!(done.is_ok(), takes, "Text {text}, state {state}: {done:?}");
            assert_eq!(ax.src.acted.len(), usize::from(takes));
        }
        let mut moved = go.clone();
        moved.x += 5;
        assert_eq!(ax.act(target, &moved, &AxAction::Press), Err("stale_target".into()));
        let other = TargetBinding { pid: 20, start_time: 9 };
        assert_eq!(ax.act(other, &go, &AxAction::Press), Err("stale_target".into()));
        // A password field is listed by role and frame only. It takes text as
        // any field does; focus and press focus it.
        let pw = table.iter().find(|e| e.role == "password").unwrap().clone();
        assert_eq!((pw.title.as_ref(), pw.value.as_ref()), (None, None));
        ax.src.acted.clear();
        assert_eq!(ax.act(target, &pw, &AxAction::Focus), Ok("ax-focus"));
        assert_eq!(ax.act(target, &pw, &AxAction::Press), Ok("ax-focus"));
        ax.src
            .nodes
            .get_mut(&obj(":1.5", "/pw"))
            .unwrap()
            .0
            .interfaces
            .push("org.a11y.atspi.EditableText".into());
        assert_eq!(ax.act(target, &pw, &AxAction::Insert("x".into())), Ok("ax-insert"));
        assert!(
            ax.src.text_reads.iter().all(|o| o.path != "/pw"),
            "its text is never read"
        );
        assert_eq!(
            ax.src.acted,
            vec![
                ("focus".into(), obj(":1.5", "/pw")),
                ("focus".into(), obj(":1.5", "/pw")),
                ("insert x".into(), obj(":1.5", "/pw"))
            ]
        );
        // The old named row is not there.
        let named = AxElement {
            role: "field".into(),
            title: Some("Password".into()),
            ..pw
        };
        assert_eq!(
            ax.act(target, &named, &AxAction::Insert("x".into())),
            Err("stale_target".into())
        );
    }

    const TARGET: TargetBinding = TargetBinding { pid: 10, start_time: 7 };
    const REGION: [f64; 4] = [100.0, 100.0, 400.0, 300.0];

    fn wait(ax: &mut AtspiAx<FakeBus>) -> Result<Vec<AxNode>, String> {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < until {
            if let Some(read) = ax.finished() {
                return read;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the read never ended");
    }

    #[test]
    fn a_read_on_its_own_thread_gives_the_same_tree_and_nothing_to_act_on() {
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        assert_eq!(ax.finished(), None, "nothing was started");
        assert!(ax.start(TARGET, REGION, [400, 300]));
        let read = wait(&mut ax).unwrap();
        assert_eq!(ax.finished(), None, "handed over once");
        let (table, _) = element_table(&read, TARGET, [400, 300]);
        let go = table.iter().find(|e| e.title.as_deref() == Some("Go")).unwrap();
        assert_eq!(
            ax.act(TARGET, go, &AxAction::Press),
            Err("stale_target".into()),
            "acting needs a read of its own"
        );
        assert_eq!(ax.tree(TARGET, REGION, [400, 300]), Ok(read.clone()));
        // A later one does not change what `act` works with.
        ax.src.nodes.clear();
        assert!(ax.start(TARGET, REGION, [400, 300]));
        assert_eq!(wait(&mut ax), Ok(vec![]));
        assert_eq!(ax.act(TARGET, go, &AxAction::Press), Ok("ax-press"));
    }

    #[test]
    fn a_read_that_fails_or_dies_on_its_own_thread_is_said() {
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        ax.src.answers = Some(1);
        assert!(ax.start(TARGET, REGION, [400, 300]));
        assert_eq!(wait(&mut ax), Err("at-spi: the app does not answer".into()));
        struct Dies;
        impl ProcessProbe for Dies {
            fn start_time(&self, _pid: u32) -> Option<u64> {
                panic!("on purpose: the reading thread dies")
            }
        }
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Dies));
        assert!(ax.start(TARGET, REGION, [400, 300]));
        assert_eq!(wait(&mut ax), Err("at-spi: reading the elements failed".into()));
        assert_eq!(ax.finished(), None);
    }
}
