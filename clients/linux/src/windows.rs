//! Top-level windows as X11 lists them, and which of them a Private-mode
//! frame may be built from. Pure: the X11 backend fills `X11Window` from
//! `_NET_CLIENT_LIST_STACKING` (or the root's children without a window
//! manager), `_NET_WM_PID`, the geometry and the map state.

use std::collections::HashMap;

use freefall_client_core::privacy::{ProcessProbe, TargetBinding, WindowInfo, is_password_manager, visible_vaults_for};

#[derive(Debug, Clone, PartialEq)]
pub struct X11Window {
    /// The client window (holds `_NET_WM_PID`).
    pub id: u32,
    /// Its top-level ancestor (the window manager's frame, or the window
    /// itself without one). Composite names a pixmap for this one.
    pub frame: u32,
    pub pid: Option<u32>,
    /// Client area in root coordinates (no decorations: the WM draws those).
    pub rect: [i32; 4],
    /// Client origin inside the frame.
    pub offset: [i32; 2],
    pub viewable: bool,
    /// `_NET_WM_STATE_HIDDEN` (minimized).
    pub hidden: bool,
}

/// A window with its owning app instance (pid plus /proc start time).
#[derive(Debug, Clone, PartialEq)]
pub struct Owned {
    pub win: X11Window,
    pub owner: TargetBinding,
}

/// Windows with a pid whose process still exists; bottom to top.
pub fn owned(windows: &[X11Window], probe: &dyn ProcessProbe) -> Vec<Owned> {
    windows
        .iter()
        .filter_map(|w| {
            let pid = w.pid?;
            let start_time = probe.start_time(pid)?;
            Some(Owned {
                win: w.clone(),
                owner: TargetBinding { pid, start_time },
            })
        })
        .collect()
}

/// The visible parts of mapped, not minimized password manager windows
/// (privacy::is_password_manager), by the names their app goes by (`names`:
/// /proc name, executable, WM_CLASS) and the window title. `windows` is in
/// stacking order, bottom to top; a window above covers a vault only when
/// `covers` says it is opaque (privacy::visible_vaults_for). Frames black the
/// parts out, in full screen and in Private mode. With `target_pid` (Private
/// mode), a vault of that process is covered only by its own windows: other
/// apps' windows are not in the frame.
pub fn password_manager_rects(
    windows: &[X11Window],
    target_pid: Option<u32>,
    names: &dyn Fn(&X11Window) -> Vec<String>,
    title: &dyn Fn(u32) -> String,
    covers: &dyn Fn(&X11Window) -> bool,
) -> Vec<[f64; 4]> {
    let shown = |w: &X11Window| w.viewable && !w.hidden && w.rect[2] > 0 && w.rect[3] > 0;
    let front_to_back: Vec<&X11Window> = windows.iter().rev().collect();
    visible_vaults_for(
        &front_to_back,
        |w| {
            let title = title(w.id);
            shown(w) && names(w).iter().any(|n| is_password_manager(n, &title))
        },
        |w| shown(w) && covers(w),
        |w| target_pid.is_some_and(|pid| w.pid == Some(pid)),
        target_pid.is_some(),
        |w| w.rect.map(|v| v as f64),
    )
}

pub fn infos(owned: &[Owned]) -> Vec<WindowInfo> {
    owned
        .iter()
        .map(|o| WindowInfo {
            owner: o.owner,
            rect: o.win.rect.map(|v| v as f64),
            on_screen: o.win.viewable && !o.win.hidden,
        })
        .collect()
}

/// [`infos`], topmost first: which monitor the target is on. A minimized
/// window is not on screen; one that is not drawn yet is.
pub fn placed(owned: &[Owned]) -> Vec<WindowInfo> {
    let mut out = infos(owned);
    out.reverse();
    out
}

/// The listing for Private mode: a window of `target` counts as on screen
/// only when `painted(frame)` says the app drew all of it since its pixmap
/// was made (see [`PaintTracker`]). Until then no frame shows it.
pub fn private_infos(owned: &[Owned], target: Option<TargetBinding>, painted: impl Fn(u32) -> bool) -> Vec<WindowInfo> {
    let mut out = infos(owned);
    if let Some(target) = target {
        for (info, o) in out.iter_mut().zip(owned) {
            if o.owner == target && !painted(o.win.frame) {
                info.on_screen = false;
            }
        }
    }
    out
}

fn clip(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

/// The target's windows a Private-mode frame is built from, bottom to top.
/// Every rect in `keep` must be one of them (clipped to the display), and
/// only windows owned by `target` are ever returned. Anything else is an
/// error: the frame is not built (fail closed).
pub fn private_sources(
    owned: &[Owned],
    target: TargetBinding,
    keep: &[[f64; 4]],
    display: [f64; 4],
) -> Result<Vec<X11Window>, String> {
    let mine: Vec<&Owned> = owned
        .iter()
        .filter(|o| o.owner == target && o.win.viewable && !o.win.hidden)
        .collect();
    let mut out: Vec<X11Window> = Vec::new();
    for k in keep {
        let found = mine
            .iter()
            .find(|o| clip(o.win.rect.map(|v| v as f64), display).is_some_and(|r| r == *k))
            .ok_or("a planned window is no longer the target's")?;
        if !out.iter().any(|w| w.id == found.win.id) {
            out.push(found.win.clone());
        }
    }
    if out.is_empty() {
        return Err("no target window".into());
    }
    // Keep the stacking order of the listing (bottom first).
    out.sort_by_key(|w| owned.iter().position(|o| o.win.id == w.id));
    Ok(out)
}

/// Whether each redirected top-level frame holds only its app's own pixels.
///
/// When Composite first redirects a window, or reallocates its pixmap (map
/// after a minimize, resize), the server seeds the pixmap from the screen,
/// other windows stacked on top included. A frame may use the window only
/// after the Damage extension has reported drawing, made after that moment,
/// that covers the whole client area. Until then the window counts as not
/// on screen, so Private mode sends no frame of it.
///
/// Not every report is drawing: the server reports the whole window as
/// changed when a Damage object is created on it, whatever its pixels are.
/// So reports count only from a point the capture picks ([`Self::count_from`]:
/// it empties the Damage object and asks the app to repaint), after each
/// change that makes a new pixmap.
#[derive(Debug, Default)]
pub struct PaintTracker {
    frames: HashMap<u32, Paint>,
}

#[derive(Debug, Clone, PartialEq)]
struct Paint {
    /// Client area inside the frame, `[x, y, w, h]`.
    client: [i32; 4],
    /// Frame size when tracking started, then from the last ConfigureNotify.
    size: [i32; 2],
    /// The parts of the client area not drawn since the last reset. A list and
    /// not one box around what was drawn: two small drawings in opposite
    /// corners would make that box cover pixels nobody drew.
    missing: Vec<[i32; 4]>,
    /// The request from which on reports count. None: the pixmap is new, and
    /// no report counts until the capture picks one.
    from: Option<u64>,
}

/// The parts of `a` outside `b`: at most four rectangles.
fn without(a: [i32; 4], b: [i32; 4]) -> Vec<[i32; 4]> {
    let (ax2, ay2) = (a[0] + a[2], a[1] + a[3]);
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = (ax2.min(b[0] + b[2]), ay2.min(b[1] + b[3]));
    if x2 <= x1 || y2 <= y1 {
        return vec![a];
    }
    [
        [a[0], a[1], a[2], y1 - a[1]],
        [a[0], y2, a[2], ay2 - y2],
        [a[0], y1, x1 - a[0], y2 - y1],
        [x2, y1, ax2 - x2, y2 - y1],
    ]
    .into_iter()
    .filter(|r| r[2] > 0 && r[3] > 0)
    .collect()
}

/// More pieces than this and the wait starts over: an app that draws in tiny
/// bits must not cost ever more time.
const MAX_PIECES: usize = 2000;

impl PaintTracker {
    pub fn tracked(&self, frame: u32) -> bool {
        self.frames.contains_key(&frame)
    }

    /// Start tracking a frame right after redirecting it (and creating its
    /// Damage object). Its client area is `client`, relative to the frame;
    /// `size` is the frame's geometry, so the first resize already counts.
    pub fn track(&mut self, frame: u32, client: [i32; 4], size: [i32; 2]) {
        self.frames.insert(
            frame,
            Paint {
                client,
                size,
                missing: vec![client],
                from: None,
            },
        );
    }

    pub fn forget(&mut self, frame: u32) {
        self.frames.remove(&frame);
    }

    fn reset(p: &mut Paint) {
        p.missing = vec![p.client];
        p.from = None;
    }

    /// Frames with a new pixmap that wait for [`Self::count_from`].
    pub fn waiting(&self) -> Vec<u32> {
        let waits = |(frame, p): (&u32, &Paint)| p.from.is_none().then_some(*frame);
        self.frames.iter().filter_map(waits).collect()
    }

    /// The Damage object was emptied by request `sequence`, and the app is
    /// asked to repaint after it: reports from there on are its drawing, as
    /// long as no window moves ([`Self::on_uncovered`]).
    pub fn count_from(&mut self, frame: u32, sequence: u64) {
        if let Some(p) = self.frames.get_mut(&frame) {
            p.missing = vec![p.client];
            p.from = Some(sequence);
        }
    }

    /// The listing saw the client area at `client`: a move or resize inside
    /// the frame means a new pixmap and a fresh wait.
    pub fn update_client(&mut self, frame: u32, client: [i32; 4]) {
        if let Some(p) = self.frames.get_mut(&frame)
            && p.client != client
        {
            p.client = client;
            Self::reset(p);
        }
    }

    /// DamageNotify with `area` relative to the frame. `sequence` is the last
    /// request the server had handled when it sent the report.
    pub fn on_damage(&mut self, frame: u32, area: [i32; 4], sequence: u64) {
        if let Some(p) = self.frames.get_mut(&frame)
            && p.from.is_some_and(|from| sequence >= from)
        {
            p.missing = p.missing.iter().flat_map(|m| without(*m, area)).collect();
            if p.missing.len() > MAX_PIECES {
                Self::reset(p);
            }
        }
    }

    /// MapNotify or UnmapNotify: the pixmap is new or gone.
    pub fn on_map_change(&mut self, frame: u32) {
        if let Some(p) = self.frames.get_mut(&frame) {
            Self::reset(p);
        }
    }

    /// ConfigureNotify: a new size means a new pixmap; a move does not
    /// (but see [`Self::on_uncovered`]).
    pub fn on_configure(&mut self, frame: u32, width: i32, height: i32) {
        if let Some(p) = self.frames.get_mut(&frame) {
            if p.size != [width, height] {
                Self::reset(p);
            }
            p.size = [width, height];
        }
    }

    /// A top-level window (this one or another) moved, came, went or changed
    /// its place in the stack. The server reports a window that moved, and
    /// what another one uncovers of it, without any drawing: the ones still
    /// waiting for their app start over. Not known here: a window that only
    /// changes its shape, which the server tells too late.
    pub fn on_uncovered(&mut self) {
        self.frames
            .values_mut()
            .filter(|p| !p.missing.is_empty())
            .for_each(Self::reset);
    }

    pub fn painted(&self, frame: u32) -> bool {
        self.frames.get(&frame).is_some_and(|p| p.missing.is_empty())
    }

    /// Pixels read per frame, kept only for frames still painted. Called after
    /// the events that arrived during the read are applied: a resize or remap
    /// between the check and the read means the read may hold a seed copy.
    pub fn keep_painted<T>(&self, reads: Vec<(u32, T)>) -> Vec<T> {
        reads
            .into_iter()
            .filter(|(frame, _)| self.painted(*frame))
            .map(|(_, r)| r)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn private_mode_target_vaults_are_not_covered_by_other_apps_windows() {
        let w = |id: u32, pid: u32, rect: [i32; 4]| X11Window {
            id,
            frame: id,
            pid: Some(pid),
            rect,
            offset: [0, 0],
            viewable: true,
            hidden: false,
        };
        // Bottom to top: 1Password (pid 10) under an opaque FixtureApp
        // window (pid 11). Scoped to pid 10, the other app covers nothing.
        let names =
            |x: &X11Window| -> Vec<String> { vec![if x.pid == Some(10) { "1password" } else { "FixtureApp" }.into()] };
        let title = |_| String::new();
        let partial = vec![w(1, 10, [0, 0, 400, 300]), w(2, 11, [200, 0, 600, 400])];
        assert_eq!(
            password_manager_rects(&partial, Some(10), &names, &title, &|_| true),
            vec![[0.0, 0.0, 400.0, 300.0]]
        );
        let covered = vec![w(1, 10, [0, 0, 400, 300]), w(2, 11, [0, 0, 400, 300])];
        assert_eq!(
            password_manager_rects(&covered, Some(10), &names, &title, &|_| true),
            vec![[0.0, 0.0, 400.0, 300.0]]
        );
        assert!(password_manager_rects(&covered, None, &names, &title, &|_| true).is_empty());
    }

    #[test]
    fn the_top_window_comes_first_and_a_minimized_one_is_not_on_screen() {
        let w = |id: u32, viewable, hidden| Owned {
            win: X11Window {
                id,
                frame: id,
                pid: Some(10),
                rect: [id as i32, 0, 10, 10],
                offset: [0, 0],
                viewable,
                hidden,
            },
            owner: TargetBinding { pid: 10, start_time: 1 },
        };
        // Bottom to top.
        let owned = [
            w(1, true, true),
            w(2, true, false),
            w(3, true, false),
            w(4, false, false),
        ];
        let seen: Vec<_> = placed(&owned).iter().map(|i| (i.rect[0], i.on_screen)).collect();
        assert_eq!(seen, [(4.0, false), (3.0, true), (2.0, true), (1.0, false)]);
        assert!(placed(&[]).is_empty());
    }

    #[test]
    fn private_mode_normal_target_still_covers_a_background_vault() {
        let w = |id: u32, pid: u32, rect: [i32; 4]| X11Window {
            id,
            frame: id,
            pid: Some(pid),
            rect,
            offset: [0, 0],
            viewable: true,
            hidden: false,
        };
        // Bottom to top: 1Password (pid 10), then the FixtureApp target
        // (pid 11) over its right half. The target is in the frame, so it
        // still covers the vault; the left half is blacked out.
        let names =
            |x: &X11Window| -> Vec<String> { vec![if x.pid == Some(10) { "1password" } else { "FixtureApp" }.into()] };
        let title = |_| String::new();
        let partial = vec![w(1, 10, [0, 0, 400, 300]), w(2, 11, [200, 0, 600, 400])];
        assert_eq!(
            password_manager_rects(&partial, Some(11), &names, &title, &|_| true),
            vec![[0.0, 0.0, 200.0, 300.0]]
        );
        let covered = vec![w(1, 10, [0, 0, 400, 300]), w(2, 11, [-10, -10, 500, 500])];
        assert!(password_manager_rects(&covered, Some(11), &names, &title, &|_| true).is_empty());
    }

    #[test]
    fn password_manager_windows_are_listed_by_app_name_and_title() {
        // Bottom to top: FixtureApp windows run under password managers'
        // names, the KDE wallet daemon by its title, a FixtureApp titled like
        // Seahorse (not one), a minimized KeePassXC, and a Bitwarden window on
        // top of the 1Password one.
        let w = |id: u32, pid: u32, rect: [i32; 4], hidden: bool| X11Window {
            id,
            frame: id,
            pid: Some(pid),
            rect,
            offset: [0, 0],
            viewable: true,
            hidden,
        };
        let list = vec![
            w(1, 10, [0, 0, 400, 300], false),
            w(2, 11, [500, 0, 400, 300], false),
            w(3, 12, [0, 400, 300, 200], false),
            w(4, 13, [0, 0, 50, 50], true),
            w(5, 14, [10, 10, 60, 60], false),
        ];
        let names = |x: &X11Window| -> Vec<String> {
            match x.pid {
                Some(10) => vec!["1password".into(), "/opt/1Password/1password".into()],
                Some(12) => vec!["kwalletd6".into()],
                Some(13) => vec!["keepassxc".into()],
                Some(14) => vec!["FixtureApp".into(), "Bitwarden".into()],
                _ => vec!["FixtureApp".into()],
            }
        };
        let title = |id: u32| match id {
            2 => "Passwords and Keys".into(),
            3 => "KDE Wallet".into(),
            _ => "FixtureApp".into(),
        };
        assert_eq!(
            password_manager_rects(&list, None, &names, &title, &|_| true),
            vec![
                [10.0, 10.0, 60.0, 60.0],
                [0.0, 400.0, 300.0, 200.0],
                // 1Password around the Bitwarden window above it.
                [0.0, 0.0, 400.0, 10.0],
                [0.0, 70.0, 400.0, 230.0],
                [0.0, 10.0, 10.0, 60.0],
                [70.0, 10.0, 330.0, 60.0],
            ]
        );
    }

    #[test]
    fn a_vault_under_another_window_is_hidden_only_where_it_shows() {
        let w = |id: u32, pid: u32, rect: [i32; 4]| X11Window {
            id,
            frame: id,
            pid: Some(pid),
            rect,
            offset: [0, 0],
            viewable: true,
            hidden: false,
        };
        // Bottom to top: a 1Password window, the FixtureApp target over its
        // right part, a translucent (32-bit) terminal over its left corner.
        let list = vec![
            w(1, 10, [0, 0, 400, 300]),
            w(2, 11, [200, 0, 600, 400]),
            w(3, 12, [0, 0, 100, 100]),
        ];
        let names =
            |x: &X11Window| -> Vec<String> { vec![if x.pid == Some(10) { "1password" } else { "FixtureApp" }.into()] };
        let title = |_| String::new();
        let opaque = |x: &X11Window| x.id != 3;
        assert_eq!(
            password_manager_rects(&list, None, &names, &title, &opaque),
            vec![[0.0, 0.0, 200.0, 300.0]]
        );
    }

    #[test]
    fn a_window_counts_only_after_damage_covers_it_and_again_after_map_or_resize() {
        let mut t = PaintTracker::default();
        assert!(!t.painted(7), "untracked is never painted");
        t.on_damage(7, [0, 0, 100, 100], 10);
        assert!(!t.painted(7), "damage before tracking does not count");
        t.track(7, [0, 20, 400, 300], [400, 320]);
        assert!(!t.painted(7), "freshly redirected: seeded from the screen");
        assert_eq!(t.waiting(), vec![7]);
        t.on_damage(7, [0, 0, 400, 320], 9);
        assert!(!t.painted(7), "no report counts before the capture says from where");
        t.count_from(7, 10);
        assert!(t.waiting().is_empty());
        t.on_damage(7, [0, 0, 400, 320], 9);
        assert!(!t.painted(7), "what the server reports by itself, late");
        t.on_damage(7, [0, 20, 400, 150], 10);
        assert!(!t.painted(7), "half the client area drawn");
        t.on_damage(7, [0, 170, 400, 150], 10);
        assert!(t.painted(7), "the whole client area drawn");
        t.on_configure(7, 400, 320);
        t.on_configure(7, 400, 320);
        t.on_uncovered();
        assert!(t.painted(7), "a move or a repeated size keeps it");
        t.on_configure(7, 500, 320);
        assert!(!t.painted(7), "resized: new pixmap");
        t.on_damage(7, [0, 0, 500, 320], 10);
        assert!(!t.painted(7), "a report about the old pixmap, or the server's own");
        assert_eq!(t.waiting(), vec![7]);
        t.count_from(7, 20);
        t.on_damage(7, [0, 0, 500, 320], 20);
        assert!(t.painted(7));
        t.on_map_change(7);
        assert!(!t.painted(7), "remapped after a minimize");
        t.count_from(7, 30);
        t.on_damage(7, [0, 0, 500, 320], u64::from(u32::MAX) + 1);
        t.update_client(7, [0, 20, 400, 300]);
        assert!(t.painted(7), "same client area");
        t.update_client(7, [0, 20, 410, 300]);
        assert!(!t.painted(7), "client area changed");
        assert_eq!(t.waiting(), vec![7]);
        // Half drawn, then something moves: the server reports the window.
        t.count_from(7, 40);
        t.on_damage(7, [0, 20, 410, 150], 41);
        t.on_uncovered();
        t.on_damage(7, [0, 0, 500, 320], 42);
        assert!(!t.painted(7), "nobody drew that");
        assert_eq!(t.waiting(), vec![7]);
        t.forget(7);
        assert!(!t.tracked(7));
        t.count_from(7, 40);
        assert!(!t.tracked(7) && t.waiting().is_empty(), "a window that is gone");
    }

    #[test]
    fn drawings_around_a_hole_do_not_count_as_the_whole_window() {
        let mut t = PaintTracker::default();
        t.track(7, [0, 0, 400, 300], [400, 300]);
        t.count_from(7, 10);
        t.on_damage(7, [0, 0, 10, 10], 10);
        t.on_damage(7, [390, 290, 10, 10], 10);
        assert!(!t.painted(7), "two corners: the middle is still the old screen");
        t.on_damage(7, [-5, -5, 500, 100], 10);
        t.on_damage(7, [0, 200, 400, 100], 10);
        t.on_damage(7, [0, 95, 200, 105], 10);
        assert!(!t.painted(7), "a strip on the right is missing");
        t.on_damage(7, [200, 95, 199, 105], 10);
        assert!(!t.painted(7), "one column of pixels is missing");
        t.on_damage(7, [399, 95, 1, 105], 10);
        assert!(t.painted(7));
        t.on_damage(7, [900, 900, 5, 5], 10);
        t.on_damage(7, [0, 0, 0, 0], 10);
        assert!(t.painted(7), "once drawn, more drawing changes nothing");
        // Drawn dot by dot: it starts over instead of growing without end,
        // and one full drawing still settles it.
        t.on_map_change(7);
        t.count_from(7, 10);
        for i in 0..20_000 {
            t.on_damage(7, [i * 2 % 400, i * 2 / 400 * 2, 1, 1], 10);
        }
        assert!(!t.painted(7) && t.frames[&7].missing.len() <= MAX_PIECES);
        assert_eq!(t.waiting(), vec![7], "the app is asked for a full repaint");
        t.count_from(7, 10);
        t.on_damage(7, [0, 0, 400, 300], 10);
        assert!(t.painted(7));
    }

    #[test]
    fn a_resize_right_after_tracking_unpaints_and_drops_what_was_read() {
        let mut t = PaintTracker::default();
        t.track(7, [0, 20, 400, 300], [400, 320]);
        t.count_from(7, 10);
        t.track(8, [0, 0, 200, 100], [200, 100]);
        t.count_from(8, 10);
        t.on_damage(7, [0, 0, 400, 320], 10);
        t.on_damage(8, [0, 0, 200, 100], 10);
        assert!(t.painted(7) && t.painted(8));
        // The first ConfigureNotify since tracking already carries a new size.
        t.on_configure(7, 500, 320);
        assert!(!t.painted(7), "resized right after tracking: new pixmap");
        // Pixels read before that event was applied are dropped.
        assert_eq!(t.keep_painted(vec![(7, "seven"), (8, "eight")]), vec!["eight"]);
    }

    #[test]
    fn no_frame_is_sent_after_a_resize_right_after_tracking() {
        use freefall_client_core::fakes::{self, FakeCapture};
        use freefall_client_core::privacy::CaptureScope;
        use freefall_client_core::transport::{Transport, mem_pair};
        use freefall_client_core::{Client, ClientConfig};
        use std::time::Duration;

        let target = TargetBinding {
            pid: 10,
            start_time: 100,
        };
        let probe = Probe(HashMap::from([(10, 100)]));
        let owned = owned(&[win(1, Some(10), [100, 100, 400, 300])], &probe);
        let frame = owned[0].win.frame;
        let mut paint = PaintTracker::default();
        paint.track(frame, [0, 0, 400, 300], [400, 300]);
        paint.count_from(frame, 10);
        paint.on_damage(frame, [0, 0, 400, 300], 10);
        paint.on_configure(frame, 500, 300);

        let (mut backends, _) = fakes::backends(Some(target));
        let mut capture = FakeCapture::new();
        capture.owner = Some(target);
        *capture.windows.borrow_mut() = private_infos(&owned, Some(target), |f| paint.painted(f));
        let grabs = capture.grabs.clone();
        backends.capture = Box::new(capture);
        let (client_end, mut brain) = mem_pair();
        let created = r#"{"type":"session.created","id":"e","session":"s_1","ts":1.0,"data":{"session":"s_1","brain":"freefall/0.2"}}"#;
        brain.send_text(created.into()).unwrap();
        let mut cfg = ClientConfig::new("freefall-linux");
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: target,
            name: "app".into(),
        };
        let mut c = Client::new(cfg, client_end, backends);
        c.start(Duration::from_secs(1)).unwrap();
        assert!(
            !c.capture_once().unwrap(),
            "the resized window is not painted: no frame"
        );
        assert_eq!(*grabs.borrow(), 0, "nothing was grabbed or sent");

        // Once the app has drawn the new pixmap, the window shows again.
        paint.count_from(frame, 20);
        paint.on_damage(frame, [0, 0, 500, 300], 20);
        assert!(private_infos(&owned, Some(target), |f| paint.painted(f))[0].on_screen);
    }

    struct Probe(HashMap<u32, u64>);
    impl ProcessProbe for Probe {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
    }

    fn win(id: u32, pid: Option<u32>, rect: [i32; 4]) -> X11Window {
        X11Window {
            id,
            frame: id + 1000,
            pid,
            rect,
            offset: [0, 0],
            viewable: true,
            hidden: false,
        }
    }

    #[test]
    fn owners_need_a_live_process_and_private_sources_are_the_targets_only() {
        let probe = Probe(HashMap::from([(10, 100), (20, 200)]));
        let mut minimized = win(4, Some(10), [0, 0, 50, 50]);
        minimized.hidden = true;
        let list = vec![
            win(1, Some(10), [100, 100, 400, 300]),
            win(2, Some(20), [100, 100, 400, 300]), // another app, same rect, above
            win(3, None, [0, 0, 1920, 1080]),       // no pid: never an owner
            win(5, Some(30), [0, 0, 10, 10]),       // process gone
            minimized,
            win(6, Some(10), [1800, 0, 400, 300]), // crosses the display edge
        ];
        let owned = owned(&list, &probe);
        assert_eq!(owned.iter().map(|o| o.win.id).collect::<Vec<_>>(), vec![1, 2, 4, 6]);
        let infos = infos(&owned);
        assert!(!infos[2].on_screen);
        let target = TargetBinding {
            pid: 10,
            start_time: 100,
        };
        let display = [0.0, 0.0, 1920.0, 1080.0];
        let keep = [[100.0, 100.0, 400.0, 300.0], [1800.0, 0.0, 120.0, 300.0]];
        let src = private_sources(&owned, target, &keep, display).unwrap();
        assert_eq!(src.iter().map(|w| w.id).collect::<Vec<_>>(), vec![1, 6]);
        // A rect that is no longer the target's: no frame.
        assert!(private_sources(&owned, target, &[[0.0, 0.0, 50.0, 50.0]], display).is_err());
        // A reused pid is another app instance.
        let reused = TargetBinding {
            pid: 10,
            start_time: 999,
        };
        assert!(private_sources(&owned, reused, &keep[..1], display).is_err());
        assert!(private_sources(&owned, target, &[], display).is_err());
    }
}
