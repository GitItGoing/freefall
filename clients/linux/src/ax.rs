//! The core's `Accessibility` over AT-SPI: read the bound target's tree, and
//! act on its elements without the pointer (Action, Component.GrabFocus,
//! EditableText). Generic over the D-Bus seam so it is tested on any OS.

use freefall_client_core::backend::{Accessibility, AxAction, Focus};
use freefall_client_core::privacy::{AxNode, ProcessProbe, SECURE_ROLE, TargetBinding};
use freefall_client_core::protocol::AxElement;

use crate::atspi::{self, Listed, Source};

pub struct AtspiAx<S: Source> {
    pub src: S,
    probe: Box<dyn ProcessProbe>,
    /// Objects behind the last tree read (the session re-reads right before acting).
    listed: Vec<Listed>,
    last_target: Option<TargetBinding>,
}

impl<S: Source> AtspiAx<S> {
    pub fn new(src: S, probe: Box<dyn ProcessProbe>) -> Self {
        AtspiAx {
            src,
            probe,
            listed: Vec::new(),
            last_target: None,
        }
    }
}

impl<S: Source> Accessibility for AtspiAx<S> {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        let (roots, listed) = atspi::read_tree(&mut self.src, target, self.probe.as_ref(), region, frame)?;
        self.listed = listed;
        self.last_target = Some(target);
        Ok(roots)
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
        if element.role == SECURE_ROLE {
            // A password field: focus only. Its text is never read or set
            // through AT-SPI; the session types keys after the user's yes.
            return match action {
                AxAction::Press | AxAction::Focus => self.src.grab_focus(&found).map(|_| "ax-focus"),
                AxAction::Insert(_) => Err("bad_command: a password field is never typed into by element".into()),
            };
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
            AxAction::Insert(text) => match self.src.info(&found) {
                Ok(info)
                    if info.has("EditableText")
                        || (info.has("Text") && atspi::has_state(&info.states, atspi::state::EDITABLE)) =>
                {
                    self.src.insert_text(&found, text).map(|_| "ax-insert")
                }
                Ok(_) => Err("bad_command: the element takes no text through accessibility (no EditableText)".into()),
                Err(_) => Err("stale_target".into()),
            },
        }
    }
}

/// Full-screen drive: no app is bound, so no tree is ever listed. The one
/// question it answers is which text field has the keyboard focus, and
/// whether it is a password field (`atspi::focus`: never a text).
pub struct FocusOnly<S: Source> {
    /// Err: why the accessibility bus could not be reached.
    src: Result<S, String>,
    front: FrontPid,
}

/// The pid of the app in front: Some(None) when the display server does not
/// say (Wayland), None when it does and there is no such app.
pub type FrontPid = Box<dyn FnMut() -> Option<Option<u32>>>;

impl<S: Source> FocusOnly<S> {
    pub fn new(src: Result<S, String>, front: FrontPid) -> Self {
        FocusOnly { src, front }
    }
}

impl<S: Source> Accessibility for FocusOnly<S> {
    fn tree(&mut self, _t: TargetBinding, _r: [f64; 4], _f: [u32; 2]) -> Result<Vec<AxNode>, String> {
        Ok(Vec::new())
    }
    fn act(&mut self, _t: TargetBinding, _e: &AxElement, _a: &AxAction) -> Result<&'static str, String> {
        Err("no_target_app".into())
    }
    fn focus(&mut self) -> Result<Focus, String> {
        let front = (self.front)().ok_or("no app in front is known")?;
        atspi::focus(self.src.as_mut().map_err(|e| e.clone())?, front)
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
            let field = &mut ax.src.nodes.get_mut(&obj(":1.5", "/name")).unwrap().0;
            field.interfaces.retain(|i| !i.ends_with("Text"));
            if text {
                field.interfaces.push("org.a11y.atspi.Text".into());
            }
            field.states[0] = field.states[0] & !editable | state;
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
        // A password field is listed by role and frame only: focus and
        // press only focus it; it is never typed into through AT-SPI (the
        // session posts keys after the user's yes).
        let pw = table.iter().find(|e| e.role == "password").unwrap().clone();
        assert_eq!((pw.title.as_ref(), pw.value.as_ref()), (None, None));
        ax.src.acted.clear();
        assert_eq!(ax.act(target, &pw, &AxAction::Focus), Ok("ax-focus"));
        assert_eq!(ax.act(target, &pw, &AxAction::Press), Ok("ax-focus"));
        assert!(ax.act(target, &pw, &AxAction::Insert("x".into())).is_err());
        assert_eq!(
            ax.src.acted,
            vec![
                ("focus".into(), obj(":1.5", "/pw")),
                ("focus".into(), obj(":1.5", "/pw"))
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

    #[test]
    fn full_screen_drive_lists_nothing_and_an_unknown_focus_is_an_error() {
        let target = TargetBinding { pid: 10, start_time: 1 };
        let mut f = FocusOnly::new(Ok(FakeBus::fixture()), Box::new(|| Some(Some(10))));
        assert_eq!(f.tree(target, [0.0, 0.0, 10.0, 10.0], [10, 10]), Ok(Vec::new()));
        assert!(f.focus().is_err());
        let mut none = FocusOnly::new(Ok(FakeBus::fixture()), Box::new(|| None));
        assert!(none.focus().unwrap_err().contains("no app in front"));
        let mut dead = FocusOnly::<FakeBus>::new(Err("no bus".into()), Box::new(|| Some(None)));
        assert_eq!(dead.focus(), Err("no bus".into()));
    }
}
