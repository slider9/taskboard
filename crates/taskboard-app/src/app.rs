//! The main window: what the board last answered (`Data`), where the reader is (`Page`, the side
//! panel, a modal), the poll (every 3 s, slower while the window is away), and the chrome around the pages: the header (the pages as tabs),
//! the alert banner, toasts and the status bar.
//!
//! Every page lives in its own module under `ui/` with a `State` struct held here and a
//! `render(m, window, cx)` function. They read `m.data` and act through [`MainWindow::post`].
use crate::backend::{Backend, CallError};
use crate::fingerprint::{self, Fingerprint, Stamped};
use crate::fmt::{self, arr, b, opt_s, s};
use crate::theme::Theme;
use crate::ui;
use gpui_kit::prelude::*;
use gpui_kit::*;
use serde_json::{Value, json};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_secs(3);
/// A poll that brings nothing new still redraws after this long without one, so ages ("5m ago",
/// "running 2h 5m") keep up.
const AGES: Duration = Duration::from_secs(15);
/// The poll while the window shows but another app is in front.
const POLL_AWAY: Duration = Duration::from_secs(15);
/// The poll while none of the window is on screen: minimized, covered, on another Space, the app hidden.
const POLL_HIDDEN: Duration = Duration::from_secs(30);
/// How long a toast stays: 3 s, one with Undo 6 s. An error stays until it is dismissed.
const TOAST_OK: Duration = Duration::from_secs(3);
const TOAST_UNDO: Duration = Duration::from_secs(6);
/// Errors stack, newest last, up to this many.
const TOASTS_MAX: usize = 3;
/// How many goals just left stay on hand to show again at once.
const RECENT_GOALS: usize = 8;
/// The least a clicked button reads "Sending…", so a quick answer doesn't flash it. None in
/// tests, whose clock only moves when told (it would bring on polls).
#[cfg(not(test))]
const HOLD: Duration = Duration::from_millis(600);
#[cfg(test)]
const HOLD: Duration = Duration::ZERO;

type Settle = Box<dyn FnOnce(&mut MainWindow, &mut Context<MainWindow>)>;

#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    Board,
    /// Every goal, as cards: active, deprioritized or finished.
    Goals,
    /// A goal ref, `G3`.
    Goal(String),
    /// The backlog: triage it by making goals from untriaged issues.
    Backlog,
    /// Every project and its goals (`ui::projects`).
    Projects,
    Days,
    /// The weekly time review (`ui::review`): which week is in `MainWindow::review`.
    Review,
    /// A weekly or monthly recap (`ui::recap`): which one is in `MainWindow::recap`.
    Recap,
    /// Each project's releases, for the projects with releases on (`ui::releases`).
    Releases,
    /// One project's releases, by project name (`ui::releases`).
    ReleasesOf(String),
    /// Each project's ideas (`ui::ideas`).
    Ideas,
    /// An idea ref, `I3` (`ui::idea`).
    Idea(String),
}

/// A place in the ⌘← / ⌘→ history: a page, and the task open over it.
#[derive(Clone, Debug, PartialEq)]
struct Nav {
    page: Page,
    task: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TaskTab {
    #[default]
    Overview,
    What,
    Context,
    Log,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Panel {
    Task { r: String, tab: TaskTab },
    Issue { r: String },
}

/// What the board last answered. `None` until the first answer. The board state, goals and home
/// answer sit behind `Rc` so pages hold them for a frame without copying them.
#[derive(Default)]
pub struct Data {
    pub state: Option<Rc<Value>>,
    pub goals: Rc<Vec<Value>>,
    /// `GET /tasks/:id` for the open task panel.
    pub task: Option<Value>,
    /// The open task's row as the page already had it, shown until `task` answers.
    pub task_card: Option<Value>,
    /// `GET /backlog/:id` for the open issue panel.
    pub issue: Option<Value>,
    /// `GET /goals/:id` for the goal page, shared with what the page builds from it.
    pub goal: Option<Rc<Value>>,
    /// `GET /sessions` for the ⌘K palette's terminals.
    pub sessions: Option<Rc<Value>>,
    /// `GET /days` for the Days page, shared with the view the page builds from it.
    pub days: Option<Rc<Value>>,
    /// `GET /home` and today's `GET /days` for the home page.
    pub home: Option<Rc<Value>>,
    pub today: Option<Rc<Value>>,
    /// The ⌘K palette's best tasks and backlog issues for what's typed (`GET /search?palette=1`).
    pub tasks: Option<Value>,
    pub backlog: Option<Value>,
    /// `GET /reviews` and the one shown, `GET /reviews/:id`, for the Review page.
    pub reviews: Option<Value>,
    pub review: Option<Value>,
    /// `GET /recaps` and the one shown, `GET /recaps/:id`, for the Recap page.
    pub recaps: Option<Value>,
    pub recap: Option<Value>,
    /// `GET /ideas/:id` for an idea's page (the Ideas page holds its own, `ui::ideas`).
    pub idea: Option<Value>,
    /// Why the last fetch of each failed (the web board's `taskErr`, `issueErr`, `goalErr`,
    /// `SS.listErr`, `SS.detailErr`): shown in place of "Loading…" while there's
    /// nothing to show, cleared by the next good answer.
    pub errs: Errs,
}

#[derive(Default, Clone, Debug)]
pub struct Errs {
    pub task: Option<String>,
    pub issue: Option<String>,
    pub goal: Option<String>,
    pub sessions: Option<String>,
    pub days: Option<String>,
    pub review: Option<String>,
    pub recap: Option<String>,
    pub ideas: Option<String>,
    pub idea: Option<String>,
}

/// The board's filter (sent with `GET /state`): the project the home page's tabs picked.
#[derive(Clone, Debug)]
pub struct Filters {
    pub project: String,
}

impl Default for Filters {
    fn default() -> Self {
        Filters { project: "all".into() }
    }
}

/// `projectNames`: every project the board knows (`state.projects`, names or objects) plus the
/// project of each goal given, without duplicates, sorted with `localeCompare`. Each caller passes
/// its own `allGoals()` list.
pub fn project_names<'a>(state: &Value, goals: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    let mut add = |n: &str| {
        if !n.is_empty() && !v.iter().any(|x| x == n) {
            v.push(n.to_string());
        }
    };
    for p in arr(state, "projects") {
        add(p.as_str().unwrap_or_else(|| s(p, "name")));
    }
    for g in goals {
        add(s(g, "project"));
    }
    v.sort_by(|a, b| ui::modals::locale_cmp(a, b));
    v
}

pub struct Toast {
    pub text: String,
    pub err: bool,
    pub at: Instant,
    /// The POST its Undo sends, if it has one.
    pub undo: Option<String>,
}

/// The main window, for the windows beside it (Settings) to open a task or a page in.
pub struct MainHandle(pub WindowHandle<MainWindow>);
impl Global for MainHandle {}

/// Opens a `taskboard://` link in the main window and brings it forward, as a clicked notification does.
pub fn open_in_main(url: &str, cx: &mut App) {
    let Some(h) = cx.try_global::<MainHandle>().map(|g| g.0) else { return };
    let _ = h.update(cx, |m, window, cx| m.arrive(url, window, cx));
}

pub struct MainWindow {
    pub backend: Arc<dyn Backend>,
    pub data: Data,
    pub filters: Filters,
    pub page: Page,
    /// Places left behind, newest last; ⌘← walks back through them.
    back: Vec<Nav>,
    /// Places ⌘← stepped away from, newest last; ⌘→ returns to them and a fresh visit clears them.
    forward: Vec<Nav>,
    pub panel: Option<Panel>,
    pub modal: Option<ui::modals::Modal>,
    /// A popover menu, by key, and where it opens.
    pub menu: Option<(String, Point<Pixels>)>,
    pub toasts: Vec<Toast>,
    /// The toast that offers back a New idea draft a link closed ("Reopen ⌘N").
    pub idea_toast: Option<Instant>,
    /// Why the last `GET /state` failed (the "isn't answering" banner).
    pub down: Option<String>,
    /// The board is up but the last `GET /state` timed out (the "slow" banner): what's shown is held.
    pub slow: Option<String>,
    /// When the board stopped answering, or turned slow ("3:05 PM"), while it hasn't answered since.
    pub down_at: Option<String>,
    pub focus: FocusHandle,
    /// The open dialog's own focus: keys go to the dialog, and Tab stays inside it.
    pub modal_focus: FocusHandle,
    /// What had focus before the dialog opened; it gets it back when the dialog closes.
    modal_return: Option<FocusHandle>,
    /// Whether the last frame drew a dialog, so one opened or closed by assignment still moves focus.
    modal_shown: bool,
    // Per-page state.
    pub board: ui::board::State,
    pub goal_page: ui::goal::State,
    pub backlog: ui::backlog::State,
    pub home: ui::home::State,
    pub task_panel: ui::task_panel::State,
    pub issue_panel: ui::issue_panel::State,
    pub days: ui::days::State,
    pub review: ui::review::State,
    pub recap: ui::recap::State,
    pub goals: ui::goals_page::State,
    pub projects: ui::projects::State,
    pub releases: ui::releases::State,
    pub ideas: ui::ideas::State,
    pub idea: ui::idea::State,
    pub search: ui::search::State,
    /// The goal list answered at least once (before that the state's goals stand in).
    goals_loaded: bool,
    /// Bumped by every refresh so a slow, older answer never overwrites a newer one.
    generation: u64,
    /// The newest refresh that has answered: behind `generation` while one is still out.
    answered: u64,
    /// `GET /state` calls still out. A poll doesn't ask again while one is: on a slow board they'd
    /// only queue up behind each other.
    states_out: usize,
    /// The generation when a change was last sent or answered: a refresh asked at or before it may
    /// have read the board before the change, so its answer is dropped whole.
    posted: u64,
    /// The refresh each part of the view (`state`, `home`, `goal_row/G3`, …) last swapped in from
    /// and the fingerprint of what it brought ([`Got::fingerprint`]): an older answer landing late
    /// doesn't put back what a newer one showed, and a poll's part answering the same skips the redraw.
    shown: std::collections::HashMap<String, (u64, u64)>,
    /// When the window last drew.
    drawn: Instant,
    /// The stamps of the board and goal list shown, which a poll asks `since` ([`Stamps`]).
    stamps: Stamps,
    /// What waits for the board's first answer after a change (see [`settle`](Self::settle)): the
    /// generation it was asked at, when the button was clicked, and what to do.
    settling: Vec<(u64, Instant, Settle)>,
    /// The task or issue whose own `GET` is out (its panel opened just now): a refresh leaves it out.
    panel_fetch: Option<String>,
    /// Likewise the goal whose page opened just now.
    goal_fetch: Option<String>,
    /// The goals opened last, newest first, so going back to one shows it at once.
    recent_goals: Vec<Rc<Value>>,
    /// The Claude Code hooks (status bar), and whether an install is running.
    pub hooks: crate::hooks::Hooks,
    pub hooks_busy: bool,
    /// A Restart Daemon from the menu is running.
    pub daemon_busy: bool,
    /// The page and name the menu bar was last built for.
    menus_for: Option<(Page, String, bool)>,
    /// How often the poll asks now ([`pace`]), and its loop.
    every: Duration,
    poller: Option<Task<()>>,
}

/// From this window width an open panel docks beside the page instead of covering it.
pub const DOCK_FROM: f32 = 1280.;
/// A docked panel's width: the task and issue panels are as wide as each other.
const PANEL_W: f32 = ui::task_panel::WIDTH;

/// Whether a window this wide docks an open panel beside the page.
pub fn docks(width: f32) -> bool {
    width >= DOCK_FROM
}

/// Whether an open panel docks beside the page at this window's width.
pub fn docked(window: &Window) -> bool {
    docks(f32::from(window.viewport_size().width))
}

/// The width a page lays itself out for: the window's, less a panel docked beside the page. Pages
/// that stack or drop columns when narrow measure this, so a docked panel doesn't crowd them.
pub fn room(m: &MainWindow, window: &Window) -> Pixels {
    let w = window.viewport_size().width;
    if m.panel.is_some() && docked(window) { w - px(PANEL_W) } else { w }
}

/// How often to poll: slower while the window is away.
fn pace(window: &Window) -> Duration {
    if !window.is_visible() {
        POLL_HIDDEN
    } else if !window.is_window_active() {
        POLL_AWAY
    } else {
        POLL
    }
}

impl MainWindow {
    pub fn new(backend: Arc<dyn Backend>, window: &mut Window, cx: &mut Context<Self>) -> MainWindow {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.set_global(ui::select::CopyFocus(focus.clone()));
        let mut m = MainWindow {
            backend,
            data: Data::default(),
            // Every launch starts on all projects, so a filter picked last time can't hide work.
            filters: Filters::default(),
            page: Page::Board,
            back: Vec::new(),
            forward: Vec::new(),
            panel: None,
            modal: None,
            menu: None,
            toasts: Vec::new(),
            idea_toast: None,
            down: None,
            focus,
            modal_focus: cx.focus_handle(),
            modal_return: None,
            modal_shown: false,
            board: Default::default(),
            goal_page: Default::default(),
            backlog: Default::default(),
            home: Default::default(),
            task_panel: Default::default(),
            issue_panel: Default::default(),
            days: Default::default(),
            review: Default::default(),
            recap: Default::default(),
            goals: Default::default(),
            projects: Default::default(),
            releases: Default::default(),
            ideas: Default::default(),
            idea: Default::default(),
            search: Default::default(),
            goals_loaded: false,
            generation: 0,
            answered: 0,
            posted: 0,
            shown: Default::default(),
            drawn: Instant::now(),
            stamps: Stamps::default(),
            settling: Vec::new(),
            panel_fetch: None,
            goal_fetch: None,
            recent_goals: Vec::new(),
            hooks: if crate::hooks::target().is_some() { crate::hooks::Hooks::Checking } else { crate::hooks::Hooks::Hidden },
            hooks_busy: false,
            daemon_busy: false,
            menus_for: None,
            down_at: None,
            slow: None,
            states_out: 0,
            every: pace(window),
            poller: None,
        };
        if let Ok(p) = std::env::var("TASKBOARD_PAGE") {
            m.page = match p.as_str() {
                "backlog" | "plan" => Page::Backlog,
                "days" => Page::Days,
                "review" => Page::Review,
                "recap" => Page::Recap,
                "goals" => Page::Goals,
                "projects" => Page::Projects,
                "releases" => Page::Releases,
                r if r.starts_with("releases:") => Page::ReleasesOf(r["releases:".len()..].into()),
                "ideas" => Page::Ideas,
                g if g.starts_with('G') => Page::Goal(g.into()),
                i if i.starts_with('I') => Page::Idea(i.into()),
                _ => Page::Board,
            };
        }
        // Dev: `TASKBOARD_PICK=B2,B3` checks those issues on the Backlog page (screenshots).
        if let Ok(p) = std::env::var("TASKBOARD_PICK") {
            m.backlog.picked = p.split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
        }
        // Dev: `TASKBOARD_GOALS_OPEN=G1,G2` opens those goals in place on the Goals page (screenshots).
        if let Ok(v) = std::env::var("TASKBOARD_GOALS_OPEN") {
            m.goals.open = v.split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
        }
        // Dev: `TASKBOARD_PROJECT=web` picks that project and `TASKBOARD_PROJECTS_OPEN=G1,G2` opens those
        // goals in place on the Projects page (screenshots).
        if let Ok(v) = std::env::var("TASKBOARD_PROJECT") {
            m.projects.selected = Some(v);
        }
        if let Ok(v) = std::env::var("TASKBOARD_PROJECTS_OPEN") {
            m.projects.open = v.split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
        }
        // Dev: `TASKBOARD_RELEASES_OPEN=R1,unreleased:web` opens those rows on the Releases page (screenshots).
        if let Ok(v) = std::env::var("TASKBOARD_RELEASES_OPEN") {
            m.releases.open = v.split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
        }
        if let Ok(r) = std::env::var("TASKBOARD_OPEN") {
            m.panel = Some(if r.starts_with('B') { Panel::Issue { r } } else { Panel::Task { r, tab: TaskTab::Overview } });
        }
        // Follow the system's light / dark switch (unless TASKBOARD_THEME or config.toml's `theme` pins one).
        cx.observe_window_appearance(window, |_, window, cx| {
            let dark = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
            let t = cx.global::<Theme>();
            let mode = crate::theme::startup_mode(dark);
            if t.mode != mode {
                let next = Theme::new(mode, t.ui_font.clone(), t.mono_font.clone());
                cx.set_global(next);
                cx.notify();
            }
        })
        .detach();
        // Poll slower while the window is away; catch up when it's back.
        cx.observe_window_activation(window, |m, window, cx| m.repace(window, cx)).detach();
        cx.observe_window_visibility(window, |m, _, window, cx| m.repace(window, cx)).detach();
        m.start_polling(cx);
        // Dev: `TASKBOARD_SEARCH=pass` opens the ⌘K palette with that query (screenshots).
        if let Ok(q) = std::env::var("TASKBOARD_SEARCH") {
            ui::search::open(&mut m, window, cx);
            if let Some(i) = &m.search.input {
                i.set_text(&q, cx);
            }
        }
        // Dev: `TASKBOARD_LINK=taskboard://task/T2?do=cancel` follows that link at startup (screenshots).
        if let Ok(u) = std::env::var("TASKBOARD_LINK") {
            m.open_link(&u, cx);
        }
        m
    }

    // -------------------------------------------------------------- navigation

    /// Change the board filter and refetch.
    pub fn set_filters(&mut self, f: Filters, cx: &mut Context<Self>) {
        // The web cleared the kept backlog cards on every project change.
        if f.project != self.filters.project {
            self.board.keep.clear();
        }
        self.filters = f;
        self.refresh(cx);
    }

    /// Esc on the board with a project picked (`railClear`): back to all projects.
    pub fn rail_clear(&mut self, cx: &mut Context<Self>) {
        self.board.keep.clear();
        self.set_filters(Filters::default(), cx);
    }

    /// "Goals" (the web's `#/goals`): the Goals page.
    pub fn open_goals(&mut self, cx: &mut Context<Self>) {
        self.go(Page::Goals, cx);
    }

    pub fn goals_loaded(&self) -> bool {
        self.goals_loaded
    }

    /// Go to a page; an open task panel stays over it.
    pub fn go(&mut self, page: Page, cx: &mut Context<Self>) {
        let to = Nav { page, task: self.here().task };
        if self.here() != to {
            self.remember();
            self.show(to, cx);
        }
    }

    /// ⌘←: the place before this one.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        let here = self.here();
        while let Some(nav) = self.back.pop() {
            if nav != here && self.keeps(&nav) {
                if self.keeps(&here) {
                    self.forward.push(here);
                }
                return self.show(nav, cx);
            }
        }
    }

    /// ⌘→: the place ⌘← left.
    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        let here = self.here();
        while let Some(nav) = self.forward.pop() {
            if nav != here && self.keeps(&nav) {
                if self.keeps(&here) {
                    self.back.push(here);
                }
                return self.show(nav, cx);
            }
        }
    }

    /// Whether ⌘← or ⌘→ has somewhere to go.
    pub fn can_go_back(&self) -> bool {
        let here = self.here();
        self.back.iter().any(|n| *n != here && self.keeps(n))
    }

    pub fn can_go_forward(&self) -> bool {
        let here = self.here();
        self.forward.iter().any(|n| *n != here && self.keeps(n))
    }

    /// Releases with no project's releases on only says so: it's no place to come back to.
    fn keeps(&self, nav: &Nav) -> bool {
        !(matches!(nav.page, Page::Releases | Page::ReleasesOf(_)) && self.releases_off())
    }

    /// No project has releases on (once the board has answered).
    pub fn releases_off(&self) -> bool {
        self.data.state.is_some() && ui::releases::projects_on(self.state()).is_empty()
    }

    /// A task's own "Back to T1": ⌘← when that's the place before this one. False when it isn't.
    pub fn back_to_task(&mut self, r: &str, cx: &mut Context<Self>) -> bool {
        let to = Nav { page: self.page.clone(), task: Some(r.to_string()) };
        if self.back.last() != Some(&to) {
            return false;
        }
        self.go_back(cx);
        true
    }

    /// The page on screen, and the task over it.
    fn here(&self) -> Nav {
        let task = match &self.panel {
            Some(Panel::Task { r, .. }) => Some(r.clone()),
            _ => None,
        };
        Nav { page: self.page.clone(), task }
    }

    /// A fresh visit: keep this place for ⌘← and drop the forward ones.
    fn remember(&mut self) {
        let here = self.here();
        if self.back.last() != Some(&here) && self.keeps(&here) {
            self.back.push(here);
        }
        self.forward.clear();
    }

    /// Go to a place without touching the history.
    fn show(&mut self, nav: Nav, cx: &mut Context<Self>) {
        if nav.task.is_none() && self.task_panel_open() {
            self.panel = None;
            self.data.task = None;
            self.data.task_card = None;
            cx.notify();
        }
        self.visit(nav.page, cx);
        if let Some(r) = nav.task {
            self.show_task(r, cx);
        }
    }

    /// Switch pages without touching the history.
    fn visit(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            // `resetPageState`: another goal's page starts empty; arriving on the Backlog starts
            // with no kept rows or selection.
            if matches!(self.page, Page::Goal(_)) {
                self.goal_page.reset_for("");
                if let Some(g) = self.data.goal.take() {
                    self.keep_goal(g);
                }
            }
            if let Page::Goal(r) = &page {
                // A goal opened lately shows as it was until its own answer lands.
                self.data.goal = self.recent_goals.iter().find(|g| g["ref"].as_str() == Some(r.as_str())).cloned();
                self.data.errs.goal = None;
                self.fetch_goal(r.clone(), cx);
            }
            if let Page::Idea(r) = &page {
                if self.data.idea.as_ref().and_then(|i| i["ref"].as_str()) != Some(r.as_str()) {
                    self.data.idea = None;
                    self.data.errs.idea = None;
                }
            }
            let entering_backlog = page == Page::Backlog;
            self.page = page;
            if entering_backlog {
                ui::backlog::enter(self);
            }
            self.menu = None;
            self.refresh(cx);
        }
    }

    /// Whether the task panel is open beside the current page.
    pub fn task_panel_open(&self) -> bool {
        matches!(self.panel, Some(Panel::Task { .. }))
    }

    pub fn open_task(&mut self, r: impl Into<String>, cx: &mut Context<Self>) {
        let r = r.into();
        if self.here().task.as_ref() != Some(&r) {
            self.remember();
        }
        self.show_task(r, cx);
    }

    fn show_task(&mut self, r: String, cx: &mut Context<Self>) {
        // The same task stays as it was (its tab too) beside a new page.
        let tab = match &self.panel {
            Some(Panel::Task { r: cur, tab }) if *cur == r => *tab,
            _ => {
                // What the clicked row already knows shows at once; the rest fills in when the
                // task's own answer lands.
                self.data.task = None;
                self.data.task_card = task_card(&self.data, &self.goals.details, &self.projects.loose_rows(), &r);
                self.data.errs.task = None;
                self.task_panel = Default::default();
                self.fetch_panel(r.clone(), format!("tasks/{r}"), cx);
                TaskTab::Overview
            }
        };
        self.panel = Some(Panel::Task { r, tab });
        self.refresh(cx);
    }

    /// A panel's own `GET` (`tasks/:id` or `backlog/:id`), so a task or issue just opened doesn't
    /// wait for the rest of a refresh.
    fn fetch_panel(&mut self, r: String, path: String, cx: &mut Context<Self>) {
        self.panel_fetch = Some(r.clone());
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            let v: Answer = cx.background_executor().spawn(async move { backend.get(&path, &[]).map_err(|e| e.message) }).await;
            let _ = this.update(cx, |m, cx| {
                if m.panel_fetch.as_ref() == Some(&r) {
                    m.panel_fetch = None;
                }
                let d = &mut m.data;
                match &m.panel {
                    Some(Panel::Task { r: cur, .. }) if *cur == r => land(&mut d.task, &mut d.errs.task, v, |v| v),
                    Some(Panel::Issue { r: cur }) if *cur == r => land(&mut d.issue, &mut d.errs.issue, v, unwrap_issue),
                    _ => return,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A goal page's own `GET /goals/:id`, so it doesn't wait for `GET /state` and the rest of a
    /// refresh. An answer from before a change is dropped and asked for again.
    fn fetch_goal(&mut self, r: String, cx: &mut Context<Self>) {
        self.goal_fetch = Some(r.clone());
        let (backend, asked) = (self.backend.clone(), self.generation);
        let path = format!("goals/{r}");
        cx.spawn(async move |this, cx| {
            let v: Answer = cx.background_executor().spawn(async move { backend.get(&path, &[]).map_err(|e| e.message) }).await;
            let _ = this.update(cx, |m, cx| {
                if m.goal_fetch.as_ref() != Some(&r) {
                    return;
                }
                m.goal_fetch = None;
                if m.page != Page::Goal(r) {
                    return;
                }
                if m.posted > asked {
                    return m.refresh(cx);
                }
                land_goal(&mut m.data.goal, &mut m.data.errs.goal, v);
                cx.notify();
            });
        })
        .detach();
    }

    /// Keep a goal just left for going back to, dropping the oldest past [`RECENT_GOALS`].
    fn keep_goal(&mut self, g: Rc<Value>) {
        self.recent_goals.retain(|x| x["ref"] != g["ref"]);
        self.recent_goals.insert(0, g);
        self.recent_goals.truncate(RECENT_GOALS);
    }

    pub fn open_issue(&mut self, r: impl Into<String>, cx: &mut Context<Self>) {
        let r = r.into();
        if !matches!(&self.panel, Some(Panel::Issue { r: cur }) if *cur == r) {
            self.data.issue = None;
            self.data.errs.issue = None;
            self.issue_panel = Default::default();
            self.fetch_panel(r.clone(), format!("backlog/{r}"), cx);
        }
        self.panel = Some(Panel::Issue { r });
        self.refresh(cx);
    }

    /// "Idea draft kept" with Reopen ⌘N on it.
    pub fn idea_draft_toast(&mut self, cx: &mut Context<Self>) {
        let at = Instant::now();
        self.idea_toast = Some(at);
        self.show_toast(Toast { text: "Idea draft kept".into(), err: false, at, undo: None }, cx);
    }

    /// A link from outside (a notification, `tb`): a dialog closes first, keeping a New idea
    /// draft for ⌘N, then the window comes up showing what the link names.
    pub fn arrive(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            self.menu = None;
            ui::ideas::put_away(self, window, cx);
        }
        // A hidden run (Slate) never comes to the front.
        if !crate::hidden::enabled() {
            window.activate_window();
        }
        self.open_link(url, cx);
    }

    /// A `taskboard://task/T12` / `goal/G3` / `release/R2` / `session/<id>` link (a clicked notification), or
    /// a web-board route after a `#` (`tasks#/goals/G3`, `#/?task=T6`), as `tb` prints them.
    /// `task/T12?do=done|cancel|stop-busy` (a terminal link menu) opens the task with its confirm
    /// over it; `?do=start|stop` on a task and `?do=run|pause|resume|unpause` on a goal act at once.
    pub fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        let (path, query) = match rest.split_once('#') {
            Some((_, route)) => route.split_once('?').unwrap_or((route, "")),
            None => rest.split_once('?').unwrap_or((rest, "")),
        };
        let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('='));
        let path = path.trim_matches('/');
        let (kind, arg) = path.split_once('/').unwrap_or((path, ""));
        if let Some(t) = param("task").filter(|t| !t.is_empty()) {
            self.open_link(path, cx);
            return self.open_task(t.to_uppercase(), cx);
        }
        match (kind, arg) {
            ("task", r) if !r.is_empty() => {
                let r = r.to_uppercase();
                self.open_task(r.clone(), cx);
                // A link menu's Mark done / Cancel task… / Stop on a busy terminal: only asks; the
                // dialog does it. Start and Stop on an idle terminal go at once, as the Task menu's do.
                let ask = match param("do") {
                    Some("done") => Some(ui::modals::Ask::Done),
                    Some("cancel") => Some(ui::modals::Ask::Cancel),
                    Some("stop-busy") => Some(ui::modals::Ask::CloseForce),
                    Some("start") => {
                        let r2 = r.clone();
                        self.post(format!("tasks/{r}/start"), json!({"mode": "new"}), cx, move |m, _, cx| m.toast(format!("Starting {r2}"), false, cx));
                        None
                    }
                    Some("stop") => {
                        let r2 = r.clone();
                        self.post(format!("tasks/{r}/close-terminal"), json!({"force": false}), cx, move |m, _, cx| m.toast(format!("Closing {r2}’s terminal"), false, cx));
                        None
                    }
                    _ => None,
                };
                if let Some(ask) = ask {
                    self.modal = Some(ui::modals::Modal::finish(r, ask));
                    cx.notify();
                }
            }
            ("issue", r) if !r.is_empty() => self.open_issue(r.to_uppercase(), cx),
            ("goal" | "goals", r) if !r.is_empty() => {
                let r = r.to_uppercase();
                ui::goal::open(self, &r, param("view") == Some("backlog"), cx);
                // `#/goals/G3?wave=2`: opened scrolled to wave 2's card.
                self.goal_page.at_wave = param("wave").and_then(|w| w.parse().ok());
                // A link menu's Start goal / Pause goal / Resume goal, as its page's buttons do them.
                match param("do") {
                    Some("run") => ui::goal::run_goal(self, &r, false, cx),
                    Some("pause") => ui::goal::set_paused(self, &r, true, cx),
                    Some("resume") => ui::goal::resume(self, &r, false, false, cx),
                    Some("unpause") => ui::goal::resume(self, &r, true, false, cx),
                    _ => {}
                }
            }
            ("goals", _) => self.open_goals(cx),
            ("idea" | "ideas", r) if !r.is_empty() => ui::idea::open(self, &r.to_uppercase(), cx),
            ("ideas", _) => self.go(Page::Ideas, cx),
            ("session", id) if !id.is_empty() => self.show_in_midna(id, cx),
            ("backlog" | "plan", _) => self.go(Page::Backlog, cx),
            ("days", _) => self.go(Page::Days, cx),
            ("review" | "reviews", id) => ui::review::open(self, id.parse().ok(), cx),
            ("recap" | "recaps", id) => ui::recap::open(self, id.parse().ok(), cx),
            ("tasks", _) => self.go(Page::Projects, cx),
            ("projects", p) => {
                if !p.is_empty() {
                    self.projects.selected = Some(p.to_string());
                }
                self.go(Page::Projects, cx);
            }
            // Before the board's first answer too, as when a link launches the app: Releases says
            // why it's empty when releases are off.
            ("release" | "releases", r) if !r.is_empty() && !self.releases_off() => ui::releases::open(self, &r.to_uppercase(), cx),
            ("release" | "releases", _) => self.go(Page::Releases, cx),
            _ => self.go(Page::Board, cx),
        }
    }

    pub fn close_panel(&mut self, cx: &mut Context<Self>) {
        // Closing a task is a step in the history: ⌘← opens it again.
        if self.task_panel_open() {
            self.remember();
        }
        self.panel = None;
        self.data.task = None;
        self.data.task_card = None;
        self.data.issue = None;
        cx.notify();
    }

    /// Opens or closes the dialog. Opening one moves focus into it; closing gives focus back to
    /// what had it before. A caller may then focus a field inside the dialog.
    pub fn set_modal(&mut self, modal: Option<ui::modals::Modal>, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = modal;
        self.sync_modal_focus(window, cx);
        cx.notify();
    }

    /// Rebuilds the menu bar when the page or its name changes: View checks the page and Window
    /// names it. Greyed items need no rebuild; macOS asks the window each time a menu opens.
    fn sync_menus(&mut self, cx: &mut Context<Self>) {
        let now = (self.page.clone(), self.page_name(), !self.releases_off());
        if self.menus_for.as_ref() == Some(&now) {
            return;
        }
        let fake = self.backend.label() == "fake";
        self.menus_for = Some(now.clone());
        cx.defer(move |cx| cx.set_menus(crate::menu_bar::menus(fake, &now.0, &now.1, now.2)));
    }

    /// Moves focus into a dialog that just opened, or back out of one that just closed.
    fn sync_modal_focus(&mut self, window: &mut Window, cx: &mut App) {
        match (self.modal.is_some(), self.modal_shown) {
            (true, false) => {
                self.modal_shown = true;
                self.modal_return = window.focused(cx).filter(|f| *f != self.modal_focus);
                window.focus(&self.modal_focus, cx);
            }
            (false, true) => {
                self.modal_shown = false;
                // Back to what had focus, unless it's gone with the dialog (a menu item, say).
                let back = self.modal_return.take().filter(|f| self.focus.contains(f, window)).unwrap_or_else(|| self.focus.clone());
                window.focus(&back, cx);
            }
            _ => {}
        }
    }

    /// Page keys (pages, Back, Forward, Search, Copy link) pause while a dialog is open, so they
    /// never act on the page behind it.
    pub fn page_keys(&self) -> bool {
        self.modal.is_none()
    }

    pub fn toggle_menu(&mut self, key: &str, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = match &self.menu {
            Some((k, _)) if k == key => None,
            _ => Some((key.to_string(), at)),
        };
        cx.notify();
    }

    pub fn menu_open(&self, key: &str) -> Option<Point<Pixels>> {
        self.menu.as_ref().filter(|(k, _)| k == key).map(|(_, p)| *p)
    }

    // -------------------------------------------------------------- toasts

    /// A toast. A plain one replaces the last plain one and goes after 3 s. An error is put in plain
    /// words, stays until it is dismissed, is announced to VoiceOver, and stacks (up to three).
    pub fn toast(&mut self, text: impl Into<String>, err: bool, cx: &mut Context<Self>) {
        let text = text.into();
        let text = if err { ui::status::plain_error(&text) } else { text };
        self.show_toast(Toast { text, err, at: Instant::now(), undo: None }, cx);
    }

    /// A toast with Undo, which POSTs `undo`; it stays 6 s.
    pub fn toast_undo(&mut self, text: impl Into<String>, undo: impl Into<String>, cx: &mut Context<Self>) {
        self.show_toast(Toast { text: text.into(), err: false, at: Instant::now(), undo: Some(undo.into()) }, cx);
    }

    /// The toast's Undo, or Edit › Undo (⌘Z) for the newest toast that has one: the toast goes and
    /// its undo is POSTed. False when no toast has an Undo.
    pub fn undo_toast(&mut self, at: Option<Instant>, cx: &mut Context<Self>) -> bool {
        let Some((at, path)) = self.toasts.iter().rev().filter(|t| at.is_none_or(|a| a == t.at)).find_map(|t| t.undo.clone().map(|u| (t.at, u))) else {
            return false;
        };
        self.dismiss_toast(at, cx);
        // What was taken back shows on the backlog's next look, not its next timed one.
        self.post(path, serde_json::json!({}), cx, |m, _, _| ui::backlog::stale(m));
        true
    }

    /// Whether Edit › Undo has a toast to undo.
    pub fn can_undo(&self) -> bool {
        self.toasts.iter().any(|t| t.undo.is_some())
    }

    /// Closes one toast (its ✕, or Undo).
    pub fn dismiss_toast(&mut self, at: Instant, cx: &mut Context<Self>) {
        self.toasts.retain(|t| t.at != at);
        cx.notify();
    }

    fn show_toast(&mut self, toast: Toast, cx: &mut Context<Self>) {
        let at = toast.at;
        let err = toast.err;
        if err {
            ui::status::announce(&toast.text);
            // The same failure twice shows once.
            self.toasts.retain(|t| !(t.err && t.text == toast.text));
        } else {
            self.toasts.retain(|t| t.err);
        }
        let stay = if toast.undo.is_some() { TOAST_UNDO } else { TOAST_OK };
        self.toasts.push(toast);
        while self.toasts.len() > TOASTS_MAX {
            self.toasts.remove(0);
        }
        if !err {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(stay).await;
                let _ = this.update(cx, |m, cx| m.dismiss_toast(at, cx));
            })
            .detach();
        }
        cx.notify();
    }

    /// The window title: the page's name, with the needs-you count in front.
    pub fn title(&self) -> String {
        page_title(&self.page_name(), self.needs_count())
    }

    /// The page's name: a goal's or an idea's own title once the board has sent it.
    pub fn page_name(&self) -> String {
        match &self.page {
            Page::Board => "Needs you".into(),
            Page::Projects => "Projects".into(),
            Page::Goals => "Goals".into(),
            Page::Goal(r) => {
                let own = self.data.goal.as_ref().filter(|g| fmt::ref_of(g, "G") == *r).map(|g| s(g, "title").to_string());
                let row = || self.data.goals.iter().find(|g| fmt::ref_of(g, "G") == *r).map(|g| s(g, "title").to_string());
                own.or_else(row).filter(|t| !t.is_empty()).unwrap_or_else(|| "Goals".into())
            }
            Page::Backlog => "Backlog".into(),
            Page::Ideas => "Ideas".into(),
            Page::Idea(r) => {
                self.data.idea.as_ref().filter(|i| fmt::ref_of(i, "I") == *r).map(|i| s(i, "title").to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Ideas".into())
            }
            Page::Days | Page::Recap => "Days".into(),
            Page::Review => "Review".into(),
            Page::Releases | Page::ReleasesOf(_) => "Releases".into(),
        }
    }

    /// Esc closes only the top layer: an open menu, then a dialog, then a popover in the panel,
    /// then the panel, then the Backlog's checked issues, then (on the board with nothing
    /// focused) the board's filters.
    pub fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An open picker closes first, giving focus back and keeping the Backlog's checks.
        if self.issue_panel.picker.as_ref().is_some_and(|p| self.menu_open(&p.key).is_some()) {
            return ui::issue_panel::close_picker(self, window, cx);
        }
        if self.menu.is_some() {
            self.menu = None;
            cx.notify();
            return;
        }
        if self.modal.is_some() {
            self.set_modal(None, window, cx);
            return;
        }
        if ui::task_panel::escape(cx) {
            return;
        }
        match &self.panel {
            Some(Panel::Task { .. }) => return self.close_panel(cx),
            Some(Panel::Issue { .. }) => return self.close_panel(cx),
            None => {}
        }
        // The checked issues go only once nothing is open over them.
        if ui::backlog::escape(self, cx) {
            return;
        }
        if self.page == Page::Board && !ui::focus::typing(window) && self.filters.project != "all" {
            self.rail_clear(cx);
        }
    }

    // -------------------------------------------------------------- calls

    /// With the board down, what would change it waits until it answers: its buttons grey and
    /// send nothing.
    pub fn paused(&self) -> bool {
        self.down.is_some()
    }

    /// `POST` to the board off the UI thread. On success runs `ok` (with the answer) and
    /// refreshes; on failure shows the board's sentence as an error toast.
    pub fn post(
        &mut self,
        path: impl Into<String>,
        body: Value,
        cx: &mut Context<Self>,
        ok: impl FnOnce(&mut MainWindow, Value, &mut Context<MainWindow>) + 'static,
    ) {
        self.post_or(path, body, cx, ok, |m, e, cx| m.toast(e.message, true, cx));
    }

    /// A terminal link (a task's, ⌘K's, a notification's): bring that terminal up in Midna.
    pub fn show_in_midna(&mut self, id: &str, cx: &mut Context<Self>) {
        let r = self.data.sessions.as_ref().and_then(|v| arr(v, "sessions").iter().find(|x| s(x, "id") == id).and_then(|x| opt_s(x, "task_ref")).map(str::to_string));
        self.focus_in_midna(format!("sessions/{id}/focus"), r, cx);
    }

    /// Bring a terminal up in Midna. With Midna down the board refuses; the toast names the task.
    pub fn focus_in_midna(&mut self, path: String, r: Option<String>, cx: &mut Context<Self>) {
        self.post_or(path, json!({}), cx, |m, _, cx| m.toast("Showing it in Midna", false, cx), move |m, e, cx| {
            let text = match (e.status == 409 && e.message.starts_with("Midna isn"), r) {
                (true, Some(r)) => format!("Midna isn’t running, so it can’t show {r}’s terminal."),
                (true, None) => "Midna isn’t running, so it can’t show that terminal.".to_string(),
                (false, _) => e.message,
            };
            m.toast(text, true, cx)
        });
    }

    /// The menu's Restart Daemon: restart the installed app's daemon off the UI thread.
    pub fn restart_daemon(&mut self, cx: &mut Context<Self>) {
        let Some(bundle) = crate::install::installed_bundle() else { return };
        if self.daemon_busy {
            return;
        }
        self.daemon_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { crate::install::restart_daemon(&bundle) }).await;
            let _ = this.update(cx, |m, cx| {
                m.daemon_busy = false;
                match r {
                    Ok(()) => m.toast("Daemon restarted", false, cx),
                    Err(e) => m.toast(e, true, cx),
                }
                m.refresh(cx);
            });
        })
        .detach();
    }

    /// Like [`post`](Self::post) with the caller handling the error (inline notes in forms).
    pub fn post_or(
        &mut self,
        path: impl Into<String>,
        body: Value,
        cx: &mut Context<Self>,
        ok: impl FnOnce(&mut MainWindow, Value, &mut Context<MainWindow>) + 'static,
        fail: impl FnOnce(&mut MainWindow, CallError, &mut Context<MainWindow>) + 'static,
    ) {
        let (backend, path) = (self.backend.clone(), path.into());
        // A refresh already out may have read the board before this change: drop its answer
        // (polls wait meanwhile) so it can't put back what the click just changed. The refresh
        // after the change answers instead.
        self.generation += 1;
        self.posted = self.generation;
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { backend.post(&path, body) }).await;
            let _ = this.update(cx, |m, cx| {
                // So may one asked (a page opened) while the change was out.
                m.posted = m.generation;
                match r {
                    Ok(v) => ok(m, v, cx),
                    Err(e) => fail(m, e, cx),
                }
                m.refresh(cx);
            });
        })
        .detach();
    }

    // -------------------------------------------------------------- polling

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        self.check_hooks(cx);
        self.schedule(cx);
    }

    /// Poll every `self.every` from now on. Replacing the held loop drops (cancels) the old one.
    fn schedule(&mut self, cx: &mut Context<Self>) {
        let every = self.every;
        self.poller = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(every).await;
                if this
                    .update(cx, |m, cx| m.poll(cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// The window came forward, went behind another app or left the screen: poll at its pace,
    /// and at once when it came back (it may have shown a 30 s old board).
    fn repace(&mut self, window: &Window, cx: &mut Context<Self>) {
        let every = pace(window);
        if every == self.every {
            return;
        }
        let back = every < self.every;
        self.every = every;
        if back {
            self.poll(cx);
            crate::install::recheck(true);
        }
        self.schedule(cx);
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        // A poll waits for a refresh that's still out (a page just opened) instead of starting over
        // and throwing its answer away.
        if self.answered == self.generation {
            self.ask(true, cx);
        }
        self.check_hooks(cx);
        crate::install::recheck(false);
    }

    /// Re-read Claude Code's config for the hooks' state (it can change outside the app).
    fn check_hooks(&mut self, cx: &mut Context<Self>) {
        let Some(want) = crate::hooks::target() else { return };
        if self.hooks_busy {
            return;
        }
        cx.spawn(async move |this, cx| {
            let h = cx.background_executor().spawn(async move { crate::hooks::check(&crate::hooks::claude_dir(), &want) }).await;
            let _ = this.update(cx, |m, cx| {
                if m.hooks != h && !m.hooks_busy {
                    m.hooks = h;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The status bar's "Install hooks" / "Reinstall hooks".
    pub fn install_hooks(&mut self, cx: &mut Context<Self>) {
        let Some(want) = crate::hooks::target().filter(|t| t.can_install) else { return };
        if self.hooks_busy {
            return;
        }
        self.hooks_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let w = want.clone();
            let r = cx.background_executor().spawn(async move { crate::hooks::install(&w) }).await;
            let h = cx.background_executor().spawn(async move { crate::hooks::check(&crate::hooks::claude_dir(), &want) }).await;
            let _ = this.update(cx, |m, cx| {
                m.hooks_busy = false;
                m.hooks = h;
                match r {
                    Ok(()) => m.toast("Hooks installed. New Claude sessions report to the board.", false, cx),
                    // It stays in the footer's summary, with Copy details, until dismissed.
                    Err(e) => ui::status::announce(&format!("Couldn’t install hooks. {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Fetch everything the current view shows, every call at once, each swapping in as it answers
    /// (see [`part`](Self::part)) so a page's own answer doesn't wait behind `GET /state`. Once all
    /// have, the refresh has answered (see [`landed`](Self::landed)).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.ask(false, cx);
    }

    /// A refresh. One for a `poll` redraws only when its answer differs from the one shown, and
    /// leaves `GET /state` out while an earlier one is still out.
    fn ask(&mut self, poll: bool, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let asked = Wants::of(self, cx);
        let skip_state = poll && self.states_out > 0;
        // Without its own state answer the refresh goes by the last one: a page's error shows only
        // while the board is answering.
        let known = skip_state.then_some(self.down.is_none() && self.slow.is_none());
        let (tx, rx) = async_channel::unbounded();
        for (key, call) in asked.clone().calls(self.stamps.since()) {
            if key == "state" {
                if skip_state {
                    continue;
                }
                self.states_out += 1;
            }
            let (backend, tx, asked) = (self.backend.clone(), tx.clone(), asked.clone());
            cx.background_executor()
                .spawn(async move {
                    let mut got = call(&*backend);
                    got.print = got.fingerprint(&asked);
                    tx.send((key, got)).await.ok()
                })
                .detach();
        }
        drop(tx);
        cx.spawn(async move |this, cx| {
            // While the board is down only the banner speaks (`S.stateErr`): a page's error waits
            // for `GET /state`, and is dropped when that failed too.
            let (mut up, mut held) = (known, Vec::new());
            while let Ok((key, got)) = rx.recv().await {
                let failed = got.failed();
                if let Some(s) = &got.state {
                    up = Some(s.is_ok());
                }
                match up {
                    None if failed => {
                        held.push((key, got));
                        continue;
                    }
                    Some(false) if failed => continue,
                    _ => {}
                }
                let mut now = vec![(key, got)];
                if up == Some(true) {
                    now.append(&mut held);
                }
                let landed = this.update(cx, |m, cx| {
                    for (key, got) in now {
                        if key == "state" {
                            m.states_out = m.states_out.saturating_sub(1);
                        }
                        m.part(generation, &asked, key, got, poll, cx);
                    }
                });
                if landed.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |m, cx| m.landed(generation, &asked, poll, cx));
        })
        .detach();
    }

    /// One call of the refresh asked at `generation` (for `asked`) answered, filling the part named
    /// `key`. The newest refresh's swaps in. One a page or panel change outdated still swaps in what
    /// the view asks for now (the board, the goals) instead of waiting a whole round trip for the
    /// newer one; one from before a change, or under a newer answer, is dropped. A poll's part that
    /// brings nothing new skips the redraw (but for ages, every [`AGES`]).
    fn part(&mut self, generation: u64, asked: &Wants, key: String, got: Got, poll: bool, cx: &mut Context<Self>) {
        let outdated = self.generation != generation;
        let got = if !outdated {
            got
        } else if (generation > self.answered || key == "state") && generation > self.posted {
            got.still(asked, &Wants::of(self, cx))
        } else {
            return;
        };
        let (at, print) = self.shown.entry(key).or_default();
        if *at > generation {
            return;
        }
        let redraw = outdated || !poll || *print != got.print || !self.settling.is_empty() || self.drawn.elapsed() >= AGES;
        // What an outdated answer keeps isn't what its fingerprint covers, so the next one redraws.
        (*at, *print) = (generation, if outdated { 0 } else { got.print });
        got.apply(self, cx);
        if redraw {
            cx.notify();
        }
    }

    /// Every call of the refresh asked at `generation` (for `asked`) has answered. After the newest
    /// one, what waited on it runs and a page that learned of more to fetch asks for it.
    fn landed(&mut self, generation: u64, asked: &Wants, poll: bool, cx: &mut Context<Self>) {
        self.answered = self.answered.max(generation);
        if self.generation != generation {
            return;
        }
        let asked_rows = &asked.goal_rows;
        let asked_releases: Vec<String> = asked.releases.iter().map(|(p, _)| p.clone()).chain(asked.release_rows.iter().cloned()).collect();
        let redraw = !poll || !self.settling.is_empty();
        self.settled(generation, cx);
        if redraw {
            cx.notify();
        }
        // A linked release whose project the page didn't know: its answer says which.
        if let Some(p) = ui::releases::focus_moves(&self.releases, &self.page) {
            self.go(Page::ReleasesOf(p), cx);
        }
        // The Goals page learns which goals are in progress from this answer; fetch the
        // ones it didn't ask for now rather than on the next poll.
        if self.page == Page::Goals && ui::goals_page::in_progress(&self.data.goals, self.goals.project()).iter().any(|r| !asked_rows.contains(r)) {
            self.refresh(cx);
        }
        // So does the Projects page, for the picked project's goals.
        if self.page == Page::Projects && ui::projects::wanted(&self.projects, self.state(), &self.data.goals).iter().any(|r| !asked_rows.contains(r)) {
            self.refresh(cx);
        }
        // Likewise the Releases page learns which projects have releases from the state.
        if is_releases(&self.page) && releases_wanted(self).iter().any(|k| !asked_releases.contains(k)) {
            self.refresh(cx);
        }
        // This answer moved Releases (turned off) to Needs you, which it didn't ask for: ask now.
        if self.page == Page::Board && asked.home.is_none() {
            self.refresh(cx);
        }
    }

    /// Run `f` once the board's answer after a change has landed (the clicked button shows what
    /// changed instead of flashing back first), and no sooner than [`HOLD`] after `since` (a quick
    /// answer still leaves the button's "Sending…" up long enough to see). Call it from a
    /// [`post`](Self::post)'s `ok`: the refresh that follows is the answer it waits for.
    pub fn settle(&mut self, since: Instant, f: impl FnOnce(&mut MainWindow, &mut Context<MainWindow>) + 'static) {
        self.settling.push((self.generation, since, Box::new(f)));
    }

    /// The refresh asked at `generation` landed: run what was waiting on an answer from after it.
    fn settled(&mut self, generation: u64, cx: &mut Context<Self>) {
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.settling).into_iter().partition(|(g, ..)| *g < generation);
        self.settling = wait;
        for (_, since, f) in due {
            let left = HOLD.saturating_sub(since.elapsed());
            if left.is_zero() {
                f(self, cx);
                continue;
            }
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(left).await;
                let _ = this.update(cx, |m, cx| {
                    f(m, cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    // -------------------------------------------------------------- helpers for pages

    pub fn state(&self) -> &Value {
        static NULL: Value = Value::Null;
        self.data.state.as_deref().unwrap_or(&NULL)
    }

    /// The board state as a handle a page keeps while it borrows the window mutably.
    pub fn state_rc(&self) -> Rc<Value> {
        self.data.state.clone().unwrap_or_default()
    }

    pub fn jira_on(&self) -> bool {
        b(&self.state()["jira"], "enabled")
    }

    pub fn needs_count(&self) -> i64 {
        fmt::i(&self.state()["counts"], "waiting")
    }

    /// `projectNames` over this window's goals (`allGoals`: non-archived).
    #[cfg(test)]
    pub fn project_names(&self) -> Vec<String> {
        project_names(self.state(), ui::goals::all_goals(self.data.state.as_deref(), self.goals_loaded.then_some(self.data.goals.as_slice())))
    }

}

// ------------------------------------------------------------------ fetching

fn is_releases(page: &Page) -> bool {
    matches!(page, Page::Releases | Page::ReleasesOf(_))
}

/// The projects a Releases page lists, and how many releases of each (none on another page).
fn releases_shown(m: &MainWindow) -> Vec<(String, usize)> {
    let limit = ui::releases::list_limit(&m.releases, &m.page);
    ui::releases::shown(m.state(), &m.page).into_iter().map(|p| (p, limit)).collect()
}

/// What a Releases page fetches: its projects' lists and its rows in full.
fn releases_wanted(m: &MainWindow) -> Vec<String> {
    let rows = ui::releases::open_rows(&m.releases, &m.page);
    releases_shown(m).into_iter().map(|(p, _)| p).chain(rows).collect()
}

/// Task `r`'s row in the lists already loaded (the board's columns, the Projects page, home, a goal
/// page), for its panel to show before `GET /tasks/:id` answers.
fn task_card(d: &Data, goal_rows: &std::collections::HashMap<String, Value>, held: &[Value], r: &str) -> Option<Value> {
    let state = d.state.as_ref();
    let columns = state.and_then(|s| s["columns"].as_object()).into_iter().flat_map(|c| c.values());
    let lists = columns
        .chain(state.map(|s| &s["planned"]))
        .chain(d.tasks.as_ref().map(|t| &t["tasks"]))
        .chain(d.goal.as_ref().map(|g| &g["tasks"]))
        .chain(goal_rows.values().map(|g| &g["tasks"]))
        .chain(d.home.as_ref().into_iter().flat_map(|h| arr(h, "goals").iter().map(|g| &g["now"])));
    let needs = d.home.as_ref().into_iter().flat_map(|h| arr(h, "needs").iter().map(|n| &n["card"]));
    lists
        .filter_map(Value::as_array)
        .flatten()
        .chain(held)
        .chain(needs)
        .find(|t| t["ref"].as_str().is_some_and(|x| crate::fmt::same_task(x, r)) && t["title"].is_string())
        .cloned()
}

/// What one refresh fetches, decided on the UI thread from the current view.
#[derive(Clone, PartialEq, Hash)]
struct Wants {
    state_q: Vec<(&'static str, String)>,
    task: Option<String>,
    issue: Option<String>,
    goal: Option<String>,
    /// The Goals page's goals in progress, each fetched in full for its row.
    goal_rows: Vec<String>,
    sessions: bool,
    days_q: Option<Vec<(&'static str, String)>>,
    /// The board's project filter, for `GET /home`.
    home: Option<String>,
    /// Needs you's Handled for you list: the project, and the held rows to ask for again.
    handled: Option<(String, Vec<i64>)>,
    /// The ⌘K palette's query, for its tasks and backlog issues (`GET /search?palette=1`).
    palette: Option<ui::search::Ask>,
    /// The Projects page: the picked project, for its open tasks outside any goal.
    loose: Option<String>,
    /// The Review page: the list, and the picked review (`None`: the newest).
    review: Option<Option<i64>>,
    /// The Recap page: the list, and the picked recap (`None`: the newest).
    recap: Option<Option<i64>>,
    /// A Releases page: the projects it lists (with how many releases of each), and its rows in full.
    releases: Vec<(String, usize)>,
    release_rows: Vec<String>,
    /// The Ideas page: its first page of `GET /ideas`, and the held ideas to ask for again.
    ideas: Option<Vec<i64>>,
    /// An idea's page, for `GET /ideas/:id`.
    idea: Option<String>,
}

/// One fetch's answer: the value, or the board's sentence for why it failed.
type Answer = Result<Value, String>;

/// One call of a refresh, answering with just its part of a [`Got`].
type Call = Box<dyn FnOnce(&dyn Backend) -> Got + Send>;

#[derive(Default)]
struct Got {
    state: Option<Result<Value, CallError>>,
    goals: Option<Value>,
    task: Option<(String, Answer)>,
    issue: Option<(String, Answer)>,
    goal: Option<(String, Answer)>,
    goal_rows: Vec<(String, Answer)>,
    sessions: Option<Answer>,
    days: Option<Answer>,
    home: Option<Value>,
    handled: Option<(String, Result<ui::paged::Fresh, String>)>,
    today: Option<Value>,
    palette: Option<(ui::search::Ask, Value)>,
    loose: Option<(String, Answer)>,
    reviews: Option<Answer>,
    review: Option<(i64, Answer)>,
    recaps: Option<Answer>,
    recap: Option<(i64, Answer)>,
    releases: Vec<(String, Answer)>,
    release_rows: Vec<(String, Answer)>,
    ideas: Option<Result<ui::paged::Fresh, String>>,
    idea: Option<(String, Answer)>,
    /// What was asked and answered, as one number ([`Got::fingerprint`]).
    print: u64,
}

impl Wants {
    fn of(m: &MainWindow, cx: &App) -> Wants {
        let mut state_q = crate::ui::board::state_query(&m.filters, &m.board.keep);
        // The goal list comes from `GET /goals` on every poll; the state needn't carry it twice.
        state_q.push(("goals", "0".into()));
        Wants {
            state_q,
            // A task or issue that just opened is fetched on its own (`fetch_panel`).
            task: match &m.panel {
                Some(Panel::Task { r, .. }) if m.panel_fetch.as_ref() != Some(r) => Some(r.clone()),
                _ => None,
            },
            issue: match &m.panel {
                Some(Panel::Issue { r }) if m.panel_fetch.as_ref() != Some(r) => Some(r.clone()),
                _ => None,
            },
            // So is a goal page that just opened (`fetch_goal`).
            goal: match &m.page {
                Page::Goal(g) if m.goal_fetch.as_ref() != Some(g) => Some(g.clone()),
                _ => None,
            },
            goal_rows: match m.page {
                Page::Goals => ui::goals_page::in_progress(&m.data.goals, m.goals.project()),
                Page::Projects => ui::projects::wanted(&m.projects, m.state(), &m.data.goals),
                _ => vec![],
            },
            // The ⌘K palette searches the terminal list too.
            sessions: ui::search::is_open(m),
            days_q: (m.page == Page::Days).then(|| m.days.query()),
            home: (m.page == Page::Board).then(|| m.filters.project.clone()),
            handled: (m.page == Page::Board).then(|| (m.filters.project.clone(), m.home.handled.recheck())),
            palette: ui::search::query(m, cx),
            loose: (m.page == Page::Projects).then(|| ui::projects::picked(m)).flatten(),
            review: (m.page == Page::Review).then_some(m.review.id),
            recap: (m.page == Page::Recap).then_some(m.recap.id),
            releases: releases_shown(m),
            release_rows: ui::releases::open_rows(&m.releases, &m.page),
            ideas: (m.page == Page::Ideas).then(|| m.ideas.held.recheck(ui::ideas::is_open)),
            idea: match &m.page {
                Page::Idea(r) => Some(r.clone()),
                _ => None,
            },
        }
    }

    /// Every call on its own, keyed by the part of the view it fills. The board and goal list are
    /// asked `since` the stamps shown.
    fn calls(self, since: Since) -> Vec<(String, Call)> {
        fn get(be: &dyn Backend, p: &str, q: &[(&str, String)]) -> Answer {
            be.get(p, q).map_err(|e| e.message)
        }
        fn add(c: &mut Vec<(String, Call)>, key: impl Into<String>, f: impl FnOnce(&dyn Backend) -> Got + Send + 'static) {
            c.push((key.into(), Box::new(f)));
        }
        let mut c = Vec::new();
        fn since_q(mut q: Vec<(&'static str, String)>, since: Option<String>) -> Vec<(&'static str, String)> {
            q.extend(since.map(|s| ("since", s)));
            q
        }
        let Wants { state_q, task, issue, goal, goal_rows, sessions, days_q, home, handled, palette, loose, review, recap, releases, release_rows, ideas, idea } = self;
        let Since { state: state_since, goals: goals_since } = since;
        add(&mut c, "state", move |be| Got { state: Some(be.get("state", &since_q(state_q, state_since))), ..Got::default() });
        add(&mut c, "goals", move |be| Got { goals: get(be, "goals", &since_q(vec![], goals_since)).ok(), ..Got::default() });
        if let Some(r) = task {
            add(&mut c, "task", move |be| Got { task: Some((r.clone(), get(be, &format!("tasks/{r}"), &[]))), ..Got::default() });
        }
        if let Some(r) = issue {
            add(&mut c, "issue", move |be| Got { issue: Some((r.clone(), get(be, &format!("backlog/{r}"), &[]))), ..Got::default() });
        }
        if let Some(r) = goal {
            add(&mut c, "goal", move |be| Got { goal: Some((r.clone(), get(be, &format!("goals/{r}"), &[]))), ..Got::default() });
        }
        for r in goal_rows {
            add(&mut c, format!("goal_row/{r}"), move |be| Got { goal_rows: vec![(r.clone(), get(be, &format!("goals/{r}"), &[]))], ..Got::default() });
        }
        if sessions {
            add(&mut c, "sessions", |be| Got { sessions: Some(get(be, "sessions", &[("project", "all".into())])), ..Got::default() });
        }
        if let Some(q) = days_q {
            add(&mut c, "days", move |be| Got { days: Some(get(be, "days", &q)), ..Got::default() });
        }
        if let Some(p) = home {
            add(&mut c, "today", |be| Got { today: get(be, "days", &[]).ok(), ..Got::default() });
            add(&mut c, "home", move |be| Got { home: get(be, "home", &[("project", p)]).ok(), ..Got::default() });
        }
        if let Some((p, ids)) = handled {
            add(&mut c, "handled", move |be| {
                let got = ui::paged::Paged::fetch(be, "handled", "items", &ui::home::handled::query(&p), ui::home::handled::PAGE, ids);
                Got { handled: Some((p, got)), ..Got::default() }
            });
        }
        if let Some(q) = palette {
            add(&mut c, "palette", move |be| Got { palette: ui::search::ask(be, &q).ok().map(|v| (q, v)), ..Got::default() });
        }
        if let Some(p) = loose {
            add(&mut c, "loose", move |be| {
                let q = [("project", p.clone()), ("goal", "none".into()), ("status", "open".into())];
                Got { loose: Some((p, get(be, "tasks", &q))), ..Got::default() }
            });
        }
        if let Some(id) = review {
            add(&mut c, "reviews", move |be| {
                let mut list = get(be, "reviews", &[]);
                // Before the first review the page shows this week so far, kept on the list as `this_week`.
                if let Ok(l) = list.as_mut() && arr(l, "reviews").is_empty() {
                    l["this_week"] = get(be, "reviews/now", &[("week", "this".into())]).unwrap_or(Value::Null);
                }
                let newest = list.as_ref().ok().and_then(|l| arr(l, "reviews").first()?["id"].as_i64());
                let review = id.or(newest).map(|id| (id, get(be, &format!("reviews/{id}"), &[])));
                Got { reviews: Some(list), review, ..Got::default() }
            });
        }
        if let Some(id) = recap {
            add(&mut c, "recaps", move |be| {
                let list = get(be, "recaps", &[]);
                let newest = list.as_ref().ok().and_then(|l| arr(l, "recaps").first()?["id"].as_i64());
                let recap = id.or(newest).map(|id| (id, get(be, &format!("recaps/{id}"), &[])));
                Got { recaps: Some(list), recap, ..Got::default() }
            });
        }
        for (p, n) in releases {
            add(&mut c, format!("releases/{p}"), move |be| Got { releases: vec![(p.clone(), get(be, "releases", &[("project", p), ("limit", n.to_string())]))], ..Got::default() });
        }
        for k in release_rows {
            add(&mut c, format!("release_row/{k}"), move |be| {
                let (path, q) = ui::releases::detail_call(&k);
                Got { release_rows: vec![(k, get(be, &path, &q))], ..Got::default() }
            });
        }
        if let Some(ids) = ideas {
            add(&mut c, "ideas", move |be| Got { ideas: Some(ui::paged::Paged::fetch(be, "ideas", "ideas", &ui::ideas::query(), ui::ideas::PAGE, ids)), ..Got::default() });
        }
        if let Some(r) = idea {
            add(&mut c, "idea", move |be| Got { idea: Some((r.clone(), get(be, &format!("ideas/{r}"), &[]))), ..Got::default() });
        }
        c
    }
}

/// The stamps of the `GET /state` and `GET /goals` answers shown ([`Got::apply`]), each with when
/// it landed in full. Asked `since` one, the board answers `{"unchanged": true}` when nothing but
/// its clocks moved, and the window keeps what it has: no copy of the board, no rebuilt pages.
#[derive(Default)]
struct Stamps {
    state: Option<(String, Instant)>,
    goals: Option<(String, Instant)>,
}

/// What a refresh asks `GET /state` and `GET /goals` since (see [`Stamps`]).
#[derive(Default)]
struct Since {
    state: Option<String>,
    goals: Option<String>,
}

impl Stamps {
    /// Each stamp younger than [`AGES`]: an older one is asked for in full, so the clocks an
    /// unchanged answer leaves out (when a terminal was last heard from, a goal's last update) and
    /// the ages the pages build from them still catch up.
    fn since(&self) -> Since {
        let fresh = |s: &Option<(String, Instant)>| s.as_ref().filter(|(_, at)| at.elapsed() < AGES).map(|(s, _)| s.clone());
        Since { state: fresh(&self.state), goals: fresh(&self.goals) }
    }

    /// Note a full answer's stamp, or, for an `unchanged` one, forget a stamp it doesn't match (an
    /// older answer landed in between) so the next poll asks in full. True for a full answer.
    fn took(slot: &mut Option<(String, Instant)>, v: &Value) -> bool {
        let stamp = v["stamp"].as_str();
        if v["unchanged"] != true {
            *slot = stamp.map(|s| (s.to_string(), Instant::now()));
            return true;
        }
        if slot.as_ref().map(|(s, _)| s.as_str()) != stamp {
            *slot = None;
        }
        false
    }
}

/// Swap in a good answer (clearing its error) or keep what's shown and remember why it failed.
fn land(slot: &mut Option<Value>, err: &mut Option<String>, answer: Answer, map: impl FnOnce(Value) -> Value) {
    match answer {
        Ok(v) => {
            *slot = Some(map(v));
            *err = None;
        }
        Err(e) => *err = Some(e),
    }
}

/// An answer lands as a new `Rc`, so the page knows to rebuild from it.
fn land_rc(slot: &mut Option<Rc<Value>>, err: &mut Option<String>, answer: Answer, map: impl FnOnce(Value) -> Value) {
    let mut v = None;
    land(&mut v, err, answer, map);
    if let Some(v) = v {
        *slot = Some(Rc::new(v));
    }
}

fn land_goal(slot: &mut Option<Rc<Value>>, err: &mut Option<String>, answer: Answer) {
    land_rc(slot, err, answer, merge_goal);
}

impl Got {
    /// Everything asked and answered, without the clocks ([`fingerprint::CLOCKS`]).
    fn fingerprint(&self, asked: &Wants) -> u64 {
        let mut f = Fingerprint::new(asked);
        // The board and goal list by their stamps, so an unchanged answer prints as the one it stands for.
        f.add(&self.state.as_ref().map(|a| a.as_ref().map(Stamped))).add(&self.goals.as_ref().map(Stamped)).add(&self.task).add(&self.issue).add(&self.goal).add(&self.goal_rows);
        f.add(&self.sessions).add(&self.home).add(&self.handled).add(&self.palette);
        f.add(&self.loose).add(&self.reviews).add(&self.review).add(&self.recaps).add(&self.recap).add(&self.releases).add(&self.release_rows);
        f.add(&self.ideas).add(&self.idea);
        f.skip = fingerprint::DAY_CLOCKS;
        f.add(&self.days).add(&self.today);
        f.finish()
    }

    /// Whether a page would show this answer's error (the board's own, `state`, is the banner's).
    fn failed(&self) -> bool {
        fn err<T, E>(r: Option<&Result<T, E>>) -> bool {
            r.is_some_and(Result::is_err)
        }
        err(self.task.as_ref().map(|(_, a)| a))
            || err(self.issue.as_ref().map(|(_, a)| a))
            || err(self.goal.as_ref().map(|(_, a)| a))
            || err(self.sessions.as_ref())
            || err(self.days.as_ref())
            || err(self.reviews.as_ref())
            || err(self.review.as_ref().map(|(_, a)| a))
            || err(self.recaps.as_ref())
            || err(self.recap.as_ref().map(|(_, a)| a))
            || err(self.ideas.as_ref())
            || err(self.idea.as_ref().map(|(_, a)| a))
    }

    /// What of an answer asked for `asked` still holds for a view that asks for `now`. Answers for one
    /// task, goal, issue and so on keep (`apply` takes them only while that one is still open); the
    /// rest keep only when the view asks for them the same way.
    fn still(mut self, asked: &Wants, now: &Wants) -> Got {
        if asked.state_q != now.state_q {
            self.state = None;
        }
        if asked.days_q != now.days_q {
            self.days = None;
        }
        if asked.home != now.home {
            self.home = None;
        }
        if asked.handled != now.handled {
            self.handled = None;
        }
        if asked.ideas != now.ideas {
            self.ideas = None;
        }
        if asked.releases != now.releases {
            self.releases.clear();
        }
        self
    }

    fn apply(self, m: &mut MainWindow, cx: &App) {
        match self.state {
            Some(Ok(v)) => {
                // An unchanged answer still sets the clock the pages' ages count from.
                fmt::set_server_now(s(&v, "now"));
                if Stamps::took(&mut m.stamps.state, &v) {
                    m.data.state = Some(Rc::new(v));
                }
                m.down = None;
                m.slow = None;
                m.down_at = None;
            }
            Some(Err(e)) => {
                if m.down.is_none() && m.slow.is_none() {
                    m.down_at = Some(chrono::Local::now().format("%-I:%M %p").to_string());
                }
                if e.slow {
                    (m.down, m.slow) = (None, Some(e.message));
                } else {
                    (m.down, m.slow) = (Some(e.message), None);
                }
            }
            None => {}
        }
        if let Some(g) = self.goals.filter(|g| Stamps::took(&mut m.stamps.goals, g)) {
            m.data.goals = Rc::new(if g.is_array() { g.as_array().cloned().unwrap_or_default() } else { arr(&g, "goals").to_vec() });
            m.goals_loaded = true;
        }
        if is_releases(&m.page) {
            // With every project's releases off the page stays and says so.
            if m.data.state.is_some() && !m.releases_off() && ui::releases::shown(m.state(), &m.page).is_empty() {
                // That project's releases were turned off.
                m.page = Page::Releases;
            }
            ui::releases::land(&mut m.releases, self.releases, self.release_rows);
        }
        // Only keep answers for what is still open.
        if let Some((q, v)) = self.palette {
            ui::search::land(m, &q, v, cx);
        }
        let d = &mut m.data;
        if let Some((r, v)) = self.task {
            if matches!(&m.panel, Some(Panel::Task { r: cur, .. }) if *cur == r) {
                land(&mut d.task, &mut d.errs.task, v, |v| v);
            }
        }
        if let Some((r, v)) = self.issue {
            if matches!(&m.panel, Some(Panel::Issue { r: cur }) if *cur == r) {
                land(&mut d.issue, &mut d.errs.issue, v, unwrap_issue);
            }
        }
        if let Some((r, v)) = self.goal {
            if m.page == Page::Goal(r) {
                land_goal(&mut d.goal, &mut d.errs.goal, v);
            }
        }
        match self.ideas.filter(|_| m.page == Page::Ideas) {
            Some(Ok(f)) => {
                d.errs.ideas = None;
                m.ideas.projects = ui::ideas::tabs(f.first());
                m.ideas.split = ui::ideas::split(f.first());
                m.ideas.held.land("ideas", f);
            }
            Some(Err(e)) => d.errs.ideas = Some(e),
            None => {}
        }
        if let Some((r, v)) = self.idea {
            if m.page == Page::Idea(r) {
                land(&mut d.idea, &mut d.errs.idea, v, |v| v);
            }
        }
        if m.page == Page::Goals {
            for (r, v) in self.goal_rows {
                if let Ok(v) = v {
                    m.goals.land(r, merge_goal(v));
                }
            }
        } else if m.page == Page::Projects {
            for (r, v) in self.goal_rows {
                if let Ok(v) = v {
                    m.projects.land(r, merge_goal(v));
                }
            }
        }
        if let Some(v) = self.sessions {
            land_rc(&mut d.sessions, &mut d.errs.sessions, v, |v| v);
        }
        if let Some(v) = self.days {
            if m.page == Page::Days {
                land_rc(&mut d.days, &mut d.errs.days, v, |v| v);
            }
        }
        if self.home.is_some() {
            d.home = self.home.map(Rc::new);
        }
        // A failed fetch keeps the rows shown; Needs you's own answer says when the board is down.
        if let Some((p, Ok(f))) = self.handled.filter(|_| m.page == Page::Board) {
            m.home.handled.land(p, f);
        }
        if self.today.is_some() {
            d.today = self.today.map(Rc::new);
        }
        if m.page == Page::Review {
            if let Some(v) = self.reviews {
                land(&mut d.reviews, &mut d.errs.review, v, |v| v);
            }
            if let Some((id, v)) = self.review {
                if m.review.id.is_none_or(|want| want == id) {
                    land(&mut d.review, &mut d.errs.review, v, |v| v);
                }
            }
        }
        if m.page == Page::Recap {
            if let Some(v) = self.recaps {
                land(&mut d.recaps, &mut d.errs.recap, v, |v| v);
            }
            if let Some((id, v)) = self.recap {
                if m.recap.id.is_none_or(|want| want == id) {
                    land(&mut d.recap, &mut d.errs.recap, v, |v| v);
                }
            }
        }
        if let Some((p, Ok(v))) = self.loose.filter(|_| m.page == Page::Projects) {
            m.projects.land_loose(p, v);
        }
    }
}

/// The board may wrap an issue: `b.issue || b`.
fn unwrap_issue(v: Value) -> Value {
    if v["issue"].is_object() { v["issue"].clone() } else { v }
}

/// The contract allows `{"goal": {...}, ...rest}`; flatten it.
fn merge_goal(v: Value) -> Value {
    match v {
        Value::Object(mut o) => {
            if let Some(Value::Object(g)) = o.remove("goal") {
                for (k, x) in g {
                    o.entry(k).or_insert(x);
                }
            }
            Value::Object(o)
        }
        v => v,
    }
}

// ------------------------------------------------------------------ actions

actions!(taskboard, [CloseOverlay, GoBoard, GoBacklog, GoProjects, GoDays, GoGoals, GoIdeas, GoReleases, NewIdea, Refresh, CopyRef, CopySelection, Search, NavBack, NavForward, FocusNext, FocusPrev, EarlierWeek, LaterWeek]);

/// Back and forward: ⌘← and ⌘→ on macOS, as in Safari; Alt+← and Alt+→ elsewhere, as in Windows'
/// browsers (Ctrl+← and Ctrl+→ move by words there).
#[cfg(target_os = "macos")]
pub const NAV_KEYS: [&str; 2] = ["cmd-left", "cmd-right"];
#[cfg(not(target_os = "macos"))]
pub const NAV_KEYS: [&str; 2] = ["alt-left", "alt-right"];

/// `secondary` is ⌘ on macOS and Ctrl elsewhere.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseOverlay, Some("MainWindow")),
        KeyBinding::new("tab", FocusNext, Some("MainWindow")),
        KeyBinding::new("shift-tab", FocusPrev, Some("MainWindow")),
        // In the sidebar's order.
        KeyBinding::new("secondary-1", GoBoard, Some("MainWindow")),
        KeyBinding::new("secondary-2", GoProjects, Some("MainWindow")),
        KeyBinding::new("secondary-3", GoGoals, Some("MainWindow")),
        KeyBinding::new("secondary-4", GoBacklog, Some("MainWindow")),
        KeyBinding::new("secondary-5", GoIdeas, Some("MainWindow")),
        KeyBinding::new("secondary-6", GoDays, Some("MainWindow")),
        KeyBinding::new("secondary-7", GoReleases, Some("MainWindow")),
        KeyBinding::new("secondary-k", Search, Some("MainWindow")),
        KeyBinding::new("secondary-n", NewIdea, Some("MainWindow")),
        KeyBinding::new("secondary-r", Refresh, Some("MainWindow")),
        KeyBinding::new("secondary-shift-c", CopyRef, Some("MainWindow")),
        KeyBinding::new("secondary-c", CopySelection, Some("MainWindow")),
        // ⌘[ first: the menu shows the first key.
        KeyBinding::new("secondary-[", NavBack, Some("MainWindow")),
        KeyBinding::new("secondary-]", NavForward, Some("MainWindow")),
        KeyBinding::new(NAV_KEYS[0], NavBack, Some("MainWindow")),
        KeyBinding::new(NAV_KEYS[1], NavForward, Some("MainWindow")),
        // Days and Week: a week earlier or later.
        KeyBinding::new("[", EarlierWeek, Some("MainWindow")),
        KeyBinding::new("]", LaterWeek, Some("MainWindow")),
        // A text field types them.
        KeyBinding::new("[", NoAction, Some(ui::text_input::CTX)),
        KeyBinding::new("]", NoAction, Some(ui::text_input::CTX)),
        KeyBinding::new("[", NoAction, Some(ui::text_input::CTX_WRAP)),
        KeyBinding::new("]", NoAction, Some(ui::text_input::CTX_WRAP)),
        // In a text field the back and forward keys move the cursor instead.
        KeyBinding::new(NAV_KEYS[0], NoAction, Some(ui::text_input::CTX)),
        KeyBinding::new(NAV_KEYS[1], NoAction, Some(ui::text_input::CTX)),
        // A text field copies its own selection.
        KeyBinding::new("secondary-c", NoAction, Some(ui::text_input::CTX)),
        // ⇧↩ starts a new line in a multi-line field (New idea's detail, answers); ↩ stays the parent's.
        KeyBinding::new("shift-enter", ui::text_input::Newline, Some(ui::text_input::CTX_WRAP)),
    ]);
}

// ------------------------------------------------------------------ render

impl MainWindow {
    /// A page key (a page, Back, Forward, Search, Copy link). It does nothing while a dialog is open.
    pub fn on_page_key(&mut self, a: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.page_keys() {
            return;
        }
        let a = a.as_any();
        if a.is::<GoBoard>() {
            self.go(Page::Board, cx)
        } else if a.is::<GoBacklog>() {
            self.go(Page::Backlog, cx)
        } else if a.is::<GoProjects>() {
            self.go(Page::Projects, cx)
        } else if a.is::<GoDays>() {
            self.go(Page::Days, cx)
        } else if a.is::<GoGoals>() {
            self.go(Page::Goals, cx)
        } else if a.is::<GoIdeas>() {
            self.go(Page::Ideas, cx)
        } else if a.is::<GoReleases>() {
            self.go(Page::Releases, cx)
        } else if a.is::<NewIdea>() {
            self.new_idea(window, cx)
        } else if a.is::<CopyRef>() {
            copy_ref(self, cx)
        } else if a.is::<Search>() {
            ui::search::open(self, window, cx)
        } else if a.is::<NavBack>() {
            self.go_back(cx)
        } else if a.is::<NavForward>() {
            self.go_forward(cx)
        }
    }

    /// New idea: a draft left typed in comes back as it was; otherwise a fresh form.
    pub fn new_idea(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.ideas.form.as_ref().filter(|f| !f.busy && (!f.title.text(cx).trim().is_empty() || !f.detail.text(cx).trim().is_empty()));
        match draft.map(|f| f.title.focus.clone()) {
            Some(focus) => {
                self.set_modal(Some(ui::modals::Modal::NewIdea), window, cx);
                window.focus(&focus, cx);
            }
            None => ui::ideas::open_form(self, window, cx),
        }
    }

    /// Tab and Shift-Tab: the next or previous control, kept inside an open dialog.
    pub fn on_focus_key(&mut self, a: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        let trap = self.modal.is_some().then(|| self.modal_focus.clone());
        ui::focus::step(a.as_any().is::<FocusPrev>(), trap.as_ref(), window, cx);
        cx.notify();
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn = Instant::now();
        // A dialog opened or closed by assignment moves focus here, as `set_modal` does.
        self.sync_modal_focus(window, cx);
        let t = cx.global::<Theme>().clone();
        window.set_window_title(&self.title());
        self.sync_menus(cx);

        let page = match self.page.clone() {
            Page::Board => ui::home::render(self, window, cx),
            Page::Goals => ui::goals_page::render(self, window, cx),
            Page::Projects => ui::projects::render(self, window, cx),
            Page::Goal(_) => ui::goal::render(self, window, cx),
            Page::Backlog => ui::backlog::render(self, window, cx),
            Page::Days => ui::days::render(self, window, cx),
            Page::Review => ui::review::render(self, window, cx),
            Page::Recap => ui::recap::render(self, window, cx),
            Page::Releases | Page::ReleasesOf(_) if self.releases_off() => releases_off_view(&t),
            Page::Releases | Page::ReleasesOf(_) => ui::releases::render(self, window, cx),
            Page::Ideas => ui::ideas::render(self, window, cx),
            Page::Idea(_) => ui::idea::render(self, window, cx),
        };
        // From DOCK_FROM wide a panel sits beside the page, which narrows to make room; narrower, it
        // floats over the page's right edge (the task panel) or over the whole window (the issue panel).
        let docked = docked(window);
        let (task_panel, panel) = match self.panel.clone() {
            Some(Panel::Task { .. }) => (Some(ui::task_panel::render(self, window, cx)), None),
            Some(Panel::Issue { .. }) => (None, Some(ui::issue_panel::render(self, docked, window, cx))),
            None => (None, None),
        };
        let (beside, task_panel, panel) = match (docked, task_panel, panel) {
            (true, Some(p), _) | (true, None, Some(p)) => (Some(p), None, None),
            (_, tp, ip) => (None, tp, ip),
        };
        let modal = self.modal.is_some().then(|| ui::modals::render(self, window, cx));

        let root = div()
            .id("main")
            .key_context("MainWindow")
            .track_focus(&self.focus)
            .on_action(cx.listener(|m, _: &CloseOverlay, window, cx| m.escape(window, cx)))
            .on_action(cx.listener(|m, a: &FocusNext, window, cx| m.on_focus_key(a, window, cx)))
            .on_action(cx.listener(|m, a: &FocusPrev, window, cx| m.on_focus_key(a, window, cx)));
        crate::menu_bar::on_actions(self, root, cx)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg)
            .text_color(t.text)
            .font_family(t.ui_font.clone())
            .text_size(px(14.))
            // Drawn first so a press that a control stops (a button, a menu) doesn't start a selection.
            .child(gpui_kit::base::TextSelectionLayer)
            // The sidebar holds the pages, search, the goals in flight and the board's health.
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(ui::sidebar::render(self, &t, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            // The window's title bar over the page: it moves the window.
                            .child(div().flex_none().h(px(12.)).on_mouse_down(MouseButton::Left, crate::settings::drag_window))
                            .children(banner(self, &t, cx))
                            .child(div().flex().flex_1().min_h_0().child(page)),
                    )
                    // Docked: beside the page, so clicking another row swaps what it shows.
                    .children(beside.map(|p| div().flex_none().h_full().w(px(PANEL_W)).child(p)))
                    // Narrower, the task panel floats over the page's right edge; no scrim, so the page stays usable.
                    .children(task_panel.map(|p| {
                        div().absolute().top_0().right_0().bottom_0().w(px(ui::task_panel::WIDTH)).max_w(relative(0.6)).child(p)
                    })),
            )
            .children(panel)
            .children(modal)
            .children(ui::health::render_menu(self, cx))
            .children(ui::status::toasts(self, &t, cx))
            .when(self.menu.is_some(), |d| {
                // A click anywhere outside an open menu closes it.
                d.child(deferred(div().id("menu-dismiss").absolute().top_0().left_0().size_full().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|m, _, window, cx| ui::issue_panel::close_picker(m, window, cx)),
                )).with_priority(2))
            })
    }
}

// ------------------------------------------------------------------ chrome view models

/// The window title: the page's name and the app's, with "(n) " in front while tasks need you.
pub fn page_title(name: &str, needs: i64) -> String {
    let base = format!("{name} — Task board");
    if needs > 0 { format!("({needs}) {base}") } else { base }
}

/// Releases with no project's releases on: why the page is empty, and how to turn them on.
fn releases_off_view(t: &Theme) -> AnyElement {
    div()
        .id("releases-page")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(20.))
        .px(px(28.))
        .pt(px(22.))
        .line_height(relative(1.4))
        .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).child("Releases"))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.))
                .py(px(48.))
                .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child("Releases are off"))
                .child(div().text_size(px(13.)).text_color(t.muted).child("No project has releases on. Turn them on with"))
                .child(div().font_family(t.mono_font.clone()).text_size(px(13.)).child("tb project set <name> --releases on")),
        )
        .into_any_element()
}

/// The alert's fixes as (label, command), one button each.
pub fn alert_actions(a: &Value) -> Vec<(String, String)> {
    arr(a, "actions").iter().filter(|x| !s(x, "label").is_empty()).map(|x| (s(x, "label").to_string(), s(x, "command").to_string())).collect()
}

/// An alert's fix button: the board opens a Claude terminal in Midna with the request typed in for
/// the owner to send. When it can't, the command goes on the clipboard instead.
pub fn run_alert_action(m: &mut MainWindow, id: &str, n: usize, label: &str, command: &str, cx: &mut Context<MainWindow>) {
    let (label, command) = (label.to_string(), command.to_string());
    m.post_or(
        format!("alerts/{id}/act"),
        json!({"n": n}),
        cx,
        move |m, _, cx| m.toast(format!("{label}: opened Claude in Midna"), false, cx),
        move |m, e, cx| {
            let midna_down = m.state()["midna"]["up"] == Value::Bool(false);
            let (text, copy) = ui::home::fix_failed(midna_down, &e.message, &command);
            if copy {
                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
            }
            m.toast(text, !copy, cx);
        },
    );
}

/// A status-bar pill: its class (`up`, `down`, `hours`, `hours closed`), label and tooltip.
#[derive(Clone, Debug, PartialEq)]
pub struct Pill {
    pub cls: &'static str,
    pub label: String,
    pub title: String,
}

/// `connPill`.
pub fn conn_pill(m: &Value) -> Pill {
    let heard = fmt::opt_s(m, "seen_at").map(|x| format!("Last heard from {}", fmt::ago(x))).unwrap_or_else(|| "Not heard from yet".into());
    if b(m, "up") {
        Pill { cls: "up", label: "Connected to Midna".into(), title: heard }
    } else {
        Pill { cls: "down", label: "Midna isn’t running".into(), title: format!("{heard}. Starting, messaging and closing terminals wait until it’s back.") }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageWin {
    /// ok, warm (75 %+), hot (90 %+); `lifted` for today's share while its limit is off for the day.
    pub level: &'static str,
    pub label: String,
    /// Bar width in percent (0–100).
    pub width: f64,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageView {
    pub stale: bool,
    pub title: String,
    pub windows: Vec<UsageWin>,
}

/// `usageLevel`.
pub fn usage_level(pct: f64) -> &'static str {
    if pct >= 90. {
        "hot"
    } else if pct >= 75. {
        "warm"
    } else {
        "ok"
    }
}

/// A JSON number as JS prints it (`35`, `35.5`).
pub(crate) fn js_num(v: &Value) -> String {
    match v.as_f64() {
        Some(f) if f.fract() == 0. && f.abs() < 1e15 => format!("{}", f as i64),
        Some(f) => format!("{f}"),
        None => v.as_str().unwrap_or("").to_string(),
    }
}

/// `usagePill`: None when there's no reading (or no windows).
pub fn usage_view(u: &Value) -> Option<UsageView> {
    let wins = arr(u, "windows");
    if !u.is_object() || wins.is_empty() {
        return None;
    }
    // The web compares with the reader's own clock (not the board's).
    let stale = fmt::parse(s(u, "seen_at")).is_some_and(|x| (fmt::device_now() - x).num_milliseconds() > 3_600_000);
    let mut title: Vec<String> = wins
        .iter()
        .map(|w| {
            let name = match s(w, "key") {
                "five_hour" => "5-hour".to_string(),
                "seven_day" => "7-day".to_string(),
                _ => s(w, "label").to_string(),
            };
            let resets = fmt::opt_s(w, "resets_at").map(|r| format!(", resets {}", fmt::day_clock(r))).unwrap_or_default();
            format!("{name} limit: {}% used{resets}", js_num(&w["pct"]))
        })
        .collect();
    let today = usage_today(&u["daily"]);
    if today.is_some() {
        title.push(s(&u["daily"], "line").to_string());
    }
    if stale {
        title.push(format!("Last read {}", fmt::ago(s(u, "seen_at"))));
    }
    let windows = wins
        .iter()
        .map(|w| {
            let pct = w["pct"].as_f64().unwrap_or(0.);
            UsageWin { level: usage_level(pct), label: s(w, "label").to_string(), width: pct.clamp(0., 100.), value: format!("{}%", js_num(&w["pct"])) }
        })
        .chain(today)
        .collect();
    Some(UsageView { stale, title: title.join("\n"), windows })
}

/// `usageToday`: today's share of the week while the daily limit is on; the bar is how much of it is
/// used, the value what's left.
fn usage_today(d: &Value) -> Option<UsageWin> {
    if d["on"] != Value::Bool(true) || !d["allowed"].is_number() {
        return None;
    }
    let allowed = d["allowed"].as_f64().unwrap_or(0.);
    let share = if allowed > 0. { d["used"].as_f64().unwrap_or(0.) / allowed * 100. } else { 100. };
    let lifted = d["overridden"] == Value::Bool(true);
    Some(UsageWin {
        level: if lifted { "lifted" } else { usage_level(share) },
        label: "Today".into(),
        width: (share.clamp(0., 100.) * 10.).round() / 10.,
        value: if lifted { "Lifted".into() } else { format!("{}% left", js_num(&d["left"])) },
    })
}

// ------------------------------------------------------------------ chrome drawing

/// `.banner`: 7px 40px, 6/10 gaps, 13px, a bottom line.
pub(crate) fn bar(bg: Hsla, fg: Hsla, line: Hsla) -> Div {
    div().flex().flex_none().items_center().flex_wrap().gap_x(px(10.)).gap_y(px(6.)).px(px(40.)).py(px(7.)).text_size(px(13.)).bg(bg).text_color(fg).border_b_1().border_color(line)
}

/// `.btn.sm` in the banner: 32px tall, 12.5px, 0 10px, radius 7. `soft` is accent on accent-soft
/// (semibold); otherwise `.ghost` (muted, no fill).
pub(crate) fn banner_btn(t: &Theme, id: impl Into<ElementId>, label: impl Into<SharedString>, soft: bool) -> Stateful<Div> {
    let text = t.text;
    crate::ui::focus::stop(t, div().id(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(32.))
        .px(px(10.))
        .rounded(px(7.))
        .text_size(px(12.5))
        .whitespace_nowrap()
        .cursor_pointer()
        .when(soft, |d| d.bg(t.accent_soft).text_color(t.accent).font_weight(FontWeight::SEMIBOLD).hover(|s| s.opacity(0.9)))
        .when(!soft, |d| d.text_color(t.muted).hover(move |s| s.text_color(text)))
        .child(label.into())
}

/// The banner lines: the board down and setup that needs a hand (see [`ui::health::banners`]),
/// then master and PR-build problems. The alerts are the home page's Needs you list.
fn banner(m: &MainWindow, t: &Theme, cx: &mut Context<MainWindow>) -> Vec<AnyElement> {
    let mut out = ui::health::banners(m, t, cx);
    out.extend(ui::prwatch::banner(m, t, cx));
    out
}

/// The banner's Copy: its text on the clipboard, and a toast.
pub fn copy_text(m: &mut MainWindow, text: &str, cx: &mut Context<MainWindow>) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    m.toast("Copied".to_string(), false, cx);
}

/// ⌘⇧C: what's open on the clipboard, to hand to a session. The side panel's task or issue wins
/// over the goal page under it; elsewhere there's nothing to copy.
pub fn open_ref(m: &MainWindow) -> Option<&str> {
    match (&m.panel, &m.page) {
        (Some(Panel::Task { r, .. } | Panel::Issue { r }), _) | (None, Page::Goal(r)) => Some(r),
        _ => None,
    }
}

fn copy_ref(m: &mut MainWindow, cx: &mut Context<MainWindow>) {
    let Some(r) = open_ref(m).map(str::to_string) else { return };
    cx.write_to_clipboard(ClipboardItem::new_string(r.clone()));
    m.toast(format!("Copied {r}"), false, cx);
}

/// `.conn`: 12.5px, 3px 10px, fully rounded, 6px gaps (line height 1.5).
pub fn pill_shell(t: &Theme, id: &'static str, fg: Hsla, bg: Hsla) -> Stateful<Div> {
    let _ = t;
    div().id(id).flex().flex_none().items_center().gap(px(6.)).py(px(3.)).px(px(10.)).rounded_full().text_size(px(12.5)).line_height(px(18.75)).whitespace_nowrap().text_color(fg).bg(bg)
}

#[cfg(test)]
mod tests {
    use super::{MainWindow, Page, Panel, TaskTab, conn_pill, page_title, usage_view};
    use crate::fmt::arr;
    use crate::parity::{golden, settle, window};
    use crate::ui;
    use serde_json::{Value, json};

    #[::core::prelude::v1::test]
    fn status_bar_matches_web() {
        let g = golden("chrome");
        g.only("connPill").check(|i| {
            let p = conn_pill(&i["midna"]);
            json!({"cls": p.cls, "label": p.label, "title": p.title})
        });
        g.only("usagePill").check(|i| match usage_view(&i["usage"]) {
            None => Value::Null,
            Some(u) => json!({"stale": u.stale, "title": u.title, "windows": u.windows.iter().map(|w| json!({"level": w.level, "label": w.label,
                "width": if w.width.fract() == 0. { json!(w.width as i64) } else { json!(w.width) }, "value": w.value})).collect::<Vec<_>>()}),
        });
    }

    #[::core::prelude::v1::test]
    fn the_title_names_the_page_and_the_app() {
        assert_eq!(page_title("Needs you", 0), "Needs you — Task board");
        assert_eq!(page_title("Needs you", 3), "(3) Needs you — Task board");
        assert_eq!(page_title("Sign-in with passkeys", 1), "(1) Sign-in with passkeys — Task board");
    }


    #[gpui_kit::test]
    fn the_task_panel_stays_open_across_pages(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            m.go(Page::Goals, cx);
            m.open_task("T1", cx);
            assert!(m.task_panel_open());
            m.go(Page::Board, cx);
            assert!(m.task_panel_open() && m.page == Page::Board, "another page keeps the panel beside it");
            if let Some(Panel::Task { tab, .. }) = m.panel.as_mut() {
                *tab = TaskTab::Log;
            }
            m.go(Page::Goal("G1".into()), cx);
            assert!(matches!(m.panel, Some(Panel::Task { tab: TaskTab::Log, .. })) && m.page == Page::Goal("G1".into()), "on the tab it was on");
            m.go_back(cx);
            assert!(matches!(m.panel, Some(Panel::Task { tab: TaskTab::Log, .. })), "⌘← keeps the tab too");
            m.go_forward(cx);
            m.escape(window, cx);
            assert!(m.panel.is_none() && m.page == Page::Goal("G1".into()), "Esc closes it and keeps the page");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_projects_page_loads_its_goals_details(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| m.go(Page::Projects, cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            let wanted = ui::projects::wanted(&m.projects, m.state(), &m.data.goals);
            assert!(!wanted.is_empty(), "the picked project has open goals");
            for r in &wanted {
                assert!(m.projects.details.contains_key(r), "{r} landed for the Projects page");
                assert!(!m.goals.details.contains_key(r), "{r} stays out of the Goals page's details");
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn cmd_left_leaves_a_task_for_the_page_it_was_opened_from(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            let task = |m: &MainWindow| match &m.panel {
                Some(Panel::Task { r, .. }) => Some(r.clone()),
                _ => None,
            };
            m.go(Page::Goals, cx);
            m.go(Page::Goal("G1".into()), cx);
            m.open_task("T1", cx);
            m.open_task("T2", cx);
            m.go_back(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goal("G1".into()), Some("T1".into())), "back to the task before");
            m.go_back(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goal("G1".into()), None), "back to the goal, not the Goals page under a task");
            m.go_back(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goals, None));
            m.go_forward(cx);
            m.go_forward(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goal("G1".into()), Some("T1".into())), "forward reopens the task");
            m.close_panel(cx);
            assert_eq!(task(m), None);
            m.go_back(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goal("G1".into()), Some("T1".into())), "a closed task is a step back");
            m.go(Page::Board, cx);
            m.go_back(cx);
            assert_eq!((m.page.clone(), task(m)), (Page::Goal("G1".into()), Some("T1".into())), "leaving a task by the sidebar comes back to it");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn cmd_left_and_right_walk_the_page_history(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.go_back(cx);
            assert!(m.page == Page::Board, "nothing to go back to");
            m.go(Page::Backlog, cx);
            m.go(Page::Goal("G2".into()), cx);
            m.go_back(cx);
            assert!(m.page == Page::Backlog);
            m.go_back(cx);
            assert!(m.page == Page::Board);
            m.go_forward(cx);
            assert!(m.page == Page::Backlog);
            m.go(Page::Days, cx);
            m.go_forward(cx);
            assert!(m.page == Page::Days, "a fresh visit drops the forward pages");
            m.go_back(cx);
            assert!(m.page == Page::Backlog);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_review_link_opens_the_review_and_marks_it_seen(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Backend as _;
        let (w, rec) = window(cx);
        let id = rec.board().post("reviews", json!({})).unwrap()["id"].as_i64().unwrap();
        w.update(cx, |m: &mut MainWindow, _, cx| m.open_link(&format!("taskboard://review/{id}"), cx)).unwrap();
        settle(cx);
        {
            use gpui_kit::AppContext as _;
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert!(m.page == Page::Review);
            assert_eq!(m.review.id, Some(id));
            assert_eq!(m.data.review.as_ref().and_then(|r| r["id"].as_i64()), Some(id));
            assert!(m.data.review.as_ref().is_some_and(|r| !r["seen_at"].is_null()), "the seen answer replaces what's shown");
        })
        .unwrap();
        let seen = format!("reviews/{id}/seen");
        assert_eq!(rec.posts().iter().filter(|(p, _)| *p == seen).count(), 1, "opening it marks it seen once");
    }

    /// A recap link opens the recap under Days, marks it seen once, and a component the app doesn't
    /// know in its stored page is left out rather than stopping the page.
    #[gpui_kit::test]
    fn a_recap_link_opens_the_recap_marks_it_seen_and_skips_an_unknown_component(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Backend as _;
        let (w, rec) = window(cx);
        let app = rec.board().app();
        let id = taskboardd::recap::save(app, "weekly", chrono::Local::now().date_naive()).unwrap();
        let mut writing = taskboardd::recap_page::compose(app, id, None).unwrap();
        writing["page"]["components"].as_array_mut().unwrap().insert(0, json!({"component": "hologram", "props": {}}));
        app.db.x("UPDATE recaps SET writing = ? WHERE id = ?", taskboardd::p![writing.to_string(), id]).unwrap();
        assert_eq!(rec.board().get("state", &[]).unwrap()["counts"]["recaps_unseen"], 1);

        w.update(cx, |m: &mut MainWindow, _, cx| m.open_link(&format!("taskboard://recap/{id}"), cx)).unwrap();
        settle(cx);
        {
            use gpui_kit::AppContext as _;
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert!(m.page == Page::Recap);
            assert_eq!(m.recap.id, Some(id));
            assert!(m.data.recap.as_ref().is_some_and(|r| !r["seen_at"].is_null()), "the seen answer replaces what's shown");
        })
        .unwrap();
        let seen = format!("recaps/{id}/seen");
        assert_eq!(rec.posts().iter().filter(|(p, _)| *p == seen).count(), 1, "opening it marks it seen once");
        assert_eq!(rec.board().get("state", &[]).unwrap()["counts"]["recaps_unseen"], 0, "the Days badge goes");
    }

    /// Review opened without a pick (the sidebar) shows the newest review.
    #[gpui_kit::test]
    fn the_review_page_opens_on_the_newest_review(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Backend as _;
        let (w, rec) = window(cx);
        rec.board().post("reviews", json!({})).unwrap();
        rec.board().post("reviews", json!({})).unwrap();
        let newest = arr(&rec.board().get("reviews", &[]).unwrap(), "reviews")[0]["id"].as_i64();
        w.update(cx, |m: &mut MainWindow, _, cx| m.go(Page::Review, cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert_eq!(m.review.id, None);
            assert!(newest.is_some());
            assert_eq!(m.data.review.as_ref().and_then(|r| r["id"].as_i64()), newest);
        })
        .unwrap();
    }

    /// A poll while a refresh is still out leaves it be; once it has answered, the next poll refreshes.
    #[gpui_kit::test]
    fn a_poll_waits_for_the_refresh_thats_out(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.refresh(cx);
            let out = m.generation;
            m.poll(cx);
            assert_eq!(m.generation, out, "the refresh that's out isn't restarted");
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert_eq!(m.answered, m.generation);
            let before = m.generation;
            m.poll(cx);
            assert_eq!(m.generation, before + 1);
        })
        .unwrap();
    }

    /// A board that's up but slow keeps what's shown and says it's slow, not down; it clears once
    /// the board answers.
    #[gpui_kit::test]
    fn a_slow_board_holds_the_view_and_reads_as_slow(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        settle(cx);
        let before = w.update(cx, |m: &mut MainWindow, _, _| m.data.state.clone()).unwrap();
        rec.stall("state");
        w.update(cx, |m: &mut MainWindow, _, cx| m.poll(cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert!(m.slow.is_some() && m.down.is_none(), "slow, not down");
            assert!(m.down_at.is_some());
            assert!(std::rc::Rc::ptr_eq(m.data.state.as_ref().unwrap(), before.as_ref().unwrap()), "the view is held");
        })
        .unwrap();
        rec.heal();
        w.update(cx, |m: &mut MainWindow, _, cx| m.poll(cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert!(m.slow.is_none() && m.down.is_none() && m.down_at.is_none())).unwrap();
    }

    /// While a `GET /state` is still out a poll asks for the rest but not the state again; a
    /// refresh (a click, a page change) still asks.
    #[gpui_kit::test]
    fn a_poll_leaves_the_state_out_while_one_is_out(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        settle(cx);
        rec.take_gets();
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert_eq!(m.states_out, 0, "every state call came back");
            m.states_out = 1;
            m.poll(cx);
        })
        .unwrap();
        settle(cx);
        let gets = rec.take_gets();
        assert!(gets.iter().any(|g| g == "goals") && !gets.iter().any(|g| g == "state"), "{gets:?}");
        w.update(cx, |m: &mut MainWindow, _, cx| m.refresh(cx)).unwrap();
        settle(cx);
        assert!(rec.take_gets().iter().any(|g| g == "state"));
    }

    /// A poll that brings nothing new doesn't redraw; one that does, a refresh, or a poll after
    /// `AGES` without a redraw does. On the Backlog page, which asks only for the board and the goal
    /// list: the Board page also asks `GET /days`, which counts the sample board's running work by
    /// the wall clock, so a few seconds after the board was seeded its answer is new.
    #[gpui_kit::test]
    fn a_poll_that_brings_nothing_new_skips_the_redraw(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| m.go(Page::Backlog, cx)).unwrap();
        settle(cx);
        let e = w.update(cx, |_, _, cx| cx.entity()).unwrap();
        let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let d2 = drawn.clone();
        cx.update(|cx| cx.observe(&e, move |_, _| d2.set(d2.get() + 1)).detach());
        let ask = |cx: &mut gpui_kit::TestAppContext, poll: bool| {
            drawn.set(0);
            w.update(cx, |m: &mut MainWindow, _, cx| if poll { m.poll(cx) } else { m.refresh(cx) }).unwrap();
            settle(cx);
            drawn.get()
        };
        assert_eq!(ask(cx, true), 0, "nothing new");
        assert!(ask(cx, false) > 0, "a refresh always redraws");
        rec.fail("state", 503, "down");
        assert!(ask(cx, true) > 0, "the board went down");
        assert_eq!(ask(cx, true), 0, "still down");
        rec.heal();
        assert!(ask(cx, true) > 0, "back up");
        w.update(cx, |m: &mut MainWindow, _, _| m.drawn -= super::AGES).unwrap();
        assert!(ask(cx, true) > 0, "ages are due");
    }

    /// Behind another app the poll slows to 15 s, off screen to 30 s; back in front it refreshes at once
    /// and goes back to every 3 s.
    #[gpui_kit::test]
    fn the_poll_slows_while_the_window_is_away(cx: &mut gpui_kit::TestAppContext) {
        use super::{POLL, POLL_AWAY, POLL_HIDDEN};
        let (w, _rec) = window(cx);
        let asked = |cx: &mut gpui_kit::TestAppContext| w.update(cx, |m: &mut MainWindow, _, _| m.generation).unwrap();
        let tick = |cx: &mut gpui_kit::TestAppContext, d: std::time::Duration| {
            cx.executor().advance_clock(d);
            settle(cx);
        };
        let vcx = &mut gpui_kit::VisualTestContext::from_window(w.into(), cx);
        vcx.update(|window, _| window.activate_window());
        settle(vcx);
        assert_eq!(w.update(vcx, |m: &mut MainWindow, _, _| m.every).unwrap(), POLL);
        let g = asked(vcx);
        tick(vcx, POLL);
        assert_eq!(asked(vcx), g + 1, "in front it polls every 3 s");

        vcx.deactivate_window();
        settle(vcx);
        let g = asked(vcx);
        tick(vcx, POLL * 2);
        assert_eq!(asked(vcx), g, "behind another app 3 s isn't enough");
        tick(vcx, POLL_AWAY - POLL * 2);
        assert_eq!(asked(vcx), g + 1, "it polls at 15 s");

        vcx.simulate_visibility_change(gpui_kit::WindowVisibility::Hidden);
        settle(vcx);
        let g = asked(vcx);
        tick(vcx, POLL_AWAY);
        assert_eq!(asked(vcx), g, "off screen 15 s isn't enough");
        tick(vcx, POLL_HIDDEN - POLL_AWAY);
        assert_eq!(asked(vcx), g + 1, "it polls at 30 s");

        let g = asked(vcx);
        vcx.simulate_visibility_change(gpui_kit::WindowVisibility::Visible);
        vcx.update(|window, _| window.activate_window());
        settle(vcx);
        assert!(asked(vcx) > g, "coming back refreshes at once");
        let g = asked(vcx);
        tick(vcx, POLL);
        assert_eq!(asked(vcx), g + 1, "and polls every 3 s again");
    }

    /// What waits on a change runs once the refresh after it lands, not before.
    #[gpui_kit::test]
    fn settle_waits_for_the_refresh_after_the_change(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let r2 = ran.clone();
        w.update(cx, |m: &mut MainWindow, _, _| m.settle(std::time::Instant::now(), move |_, _| r2.set(true))).unwrap();
        w.update(cx, |m: &mut MainWindow, _, cx| m.settled(m.generation, cx)).unwrap();
        assert!(!ran.get(), "an answer asked before the change doesn't count");
        w.update(cx, |m: &mut MainWindow, _, cx| m.refresh(cx)).unwrap();
        settle(cx);
        assert!(ran.get());
    }

    /// A refresh out when a change is posted may predate it: its answer is dropped.
    #[gpui_kit::test]
    fn a_post_drops_the_refresh_already_out(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.refresh(cx);
            let out = m.generation;
            m.post("alerts/a1/dismiss", json!({}), cx, |_, _, _| {});
            assert!(m.generation > out, "the refresh that's out is now stale");
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.answered, m.generation, "the refresh after the post answers")).unwrap();
    }

    /// A refresh asked now whose answer lands only after `then` ran (a slow board), with the board
    /// and goals it read marked "slow".
    fn slow_refresh(m: &mut MainWindow, rec: &crate::parity::Recording, cx: &mut gpui_kit::Context<MainWindow>, then: impl FnOnce(&mut MainWindow, &mut gpui_kit::Context<MainWindow>)) {
        m.generation += 1;
        let out = m.generation;
        let asked = super::Wants::of(m, cx);
        let mut parts: Vec<_> = asked.clone().calls(super::Since::default()).into_iter().map(|(k, call)| (k, call(rec))).collect();
        for (_, got) in &mut parts {
            if let Some(Ok(s)) = got.state.as_mut() {
                s["marker"] = json!("slow");
            }
            if got.goals.is_some() {
                got.goals = Some(json!([{"ref": "G99", "title": "Slow"}]));
            }
            if let Some(h) = got.home.as_mut() {
                h["marker"] = json!("slow");
            }
        }
        then(m, cx);
        for (k, got) in parts {
            m.part(out, &asked, k, got, false, cx);
        }
        m.landed(out, &asked, false, cx);
    }

    /// Each call's answer swaps in as it lands: the Days page fills while `/state` is still out,
    /// and the refresh counts as answered only once all have.
    #[gpui_kit::test]
    fn a_page_answer_lands_before_the_board(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.page = Page::Days;
            m.generation += 1;
            let out = m.generation;
            let asked = super::Wants::of(m, cx);
            let before = m.data.state.clone();
            m.part(out, &asked, "days".into(), super::Got { days: Some(Ok(json!({"marker": "days"}))), ..Default::default() }, false, cx);
            assert_eq!(m.data.days.as_ref().map(|d| d["marker"].clone()), Some(json!("days")));
            assert!(std::rc::Rc::ptr_eq(m.data.state.as_ref().unwrap(), before.as_ref().unwrap()), "the board hasn't answered yet");
            assert!(m.answered < out, "the refresh is still out");
            m.landed(out, &asked, false, cx);
            assert_eq!(m.answered, out);
        })
        .unwrap();
    }

    /// An older refresh's answer that lands after a newer one's doesn't put the old one back.
    #[gpui_kit::test]
    fn an_older_answer_landing_late_is_dropped(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            let home = |marker: &str| super::Got { home: Some(json!({"marker": marker})), ..Default::default() };
            m.generation += 1;
            let old = m.generation;
            let asked = super::Wants::of(m, cx);
            m.generation += 1;
            let new = m.generation;
            m.part(new, &asked, "home".into(), home("new"), false, cx);
            m.part(old, &asked, "home".into(), home("old"), false, cx);
            assert_eq!(m.data.home.as_ref().map(|h| h["marker"].clone()), Some(json!("new")));
        })
        .unwrap();
    }

    /// A poll asks the board and goal list `since` the stamps shown: when nothing moved the window
    /// keeps what it has (no copy, no rebuilt page), a change lands in full, and a stamp older than
    /// the ages' redraw is asked for in full again.
    #[gpui_kit::test]
    fn an_unchanged_poll_keeps_the_board_it_has(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Backend;
        use std::rc::Rc;
        let (w, rec) = window(cx);
        settle(cx);
        let (state, goals) = w
            .update(cx, |m: &mut MainWindow, _, cx| {
                let since = m.stamps.since();
                assert!(since.state.is_some() && since.goals.is_some(), "the answers came stamped");
                let held = (m.data.state.clone().unwrap(), m.data.goals.clone());
                m.ask(true, cx);
                held
            })
            .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert!(Rc::ptr_eq(m.data.state.as_ref().unwrap(), &state), "the same board");
            assert!(Rc::ptr_eq(&m.data.goals, &goals), "the same goal list");
            rec.post("/goals", json!({"name": "Moved", "project": "webapp"})).unwrap();
            m.ask(true, cx);
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert!(!Rc::ptr_eq(&m.data.goals, &goals), "a change lands in full");
            assert!(m.data.goals.iter().any(|g| g["name"] == "Moved"));
            let at = &mut m.stamps.state.as_mut().unwrap().1;
            *at = at.checked_sub(super::AGES).unwrap();
            assert!(m.stamps.since().state.is_none(), "an old stamp asks in full");
        })
        .unwrap();
    }

    /// An unchanged answer for a stamp other than the one shown (an older answer landed in
    /// between) forgets the stamp, so the next poll asks in full.
    #[::core::prelude::v1::test]
    fn an_unchanged_answer_for_another_stamp_asks_in_full_next() {
        let mut slot = None;
        assert!(super::Stamps::took(&mut slot, &json!({"stamp": "a", "columns": {}})));
        assert!(!super::Stamps::took(&mut slot, &json!({"unchanged": true, "stamp": "a"})));
        assert_eq!(slot.as_ref().map(|(s, _)| s.as_str()), Some("a"));
        assert!(!super::Stamps::took(&mut slot, &json!({"unchanged": true, "stamp": "b"})));
        assert!(slot.is_none());
    }

    /// Opening a page while a slow refresh is out keeps the board and goals it read instead of
    /// waiting a whole round trip for the newer one; the old page's own answer is dropped.
    #[gpui_kit::test]
    fn a_page_change_keeps_the_board_from_the_refresh_out(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            slow_refresh(m, &rec, cx, |m, cx| m.go(Page::Projects, cx));
            assert_eq!(m.state()["marker"], "slow", "the board it read lands");
            assert!(m.data.goals.iter().any(|g| g["ref"] == "G99"), "so do the goals");
            assert!(m.data.home.as_ref().is_none_or(|h| h["marker"] != "slow"), "the Board page's own answer doesn't");
        })
        .unwrap();
    }

    /// A slow refresh out when a change is posted may put back what the click changed: none of it lands.
    #[gpui_kit::test]
    fn a_post_drops_all_of_the_slow_refresh_out(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            slow_refresh(m, &rec, cx, |m, cx| m.post("alerts/a1/dismiss", json!({}), cx, |_, _, _| {}));
            assert_ne!(m.state()["marker"], "slow");
            assert!(!m.data.goals.iter().any(|g| g["ref"] == "G99"));
        })
        .unwrap();
    }

    /// An issue's panel fills from its own fetch rather than with the rest of a refresh (here
    /// `/state` fails, which holds the rest back).
    #[gpui_kit::test]
    fn an_issue_panel_does_not_wait_for_the_refresh(cx: &mut gpui_kit::TestAppContext) {
        let (w, rec) = window(cx);
        rec.fail("state", 503, "slow");
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.open_issue("B1", cx);
            assert_eq!(super::Wants::of(m, cx).issue, None, "the refresh leaves it to its own fetch");
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert!(m.data.issue.as_ref().is_some_and(|b| b["title"].is_string()), "B1 loaded");
            assert_eq!(super::Wants::of(m, cx).issue.as_deref(), Some("B1"), "later refreshes keep it current");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn cmd_left_in_a_text_field_stays_on_the_page(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        let draw = |cx: &mut gpui_kit::TestAppContext| {
            use gpui_kit::AppContext as _;
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
            settle(cx);
        };
        w.update(cx, |m: &mut MainWindow, _, cx| m.go(Page::Projects, cx)).unwrap();
        w.update(cx, |m: &mut MainWindow, window, cx| ui::search::open(m, window, cx)).unwrap();
        draw(cx);
        cx.simulate_keystrokes(w.into(), crate::app::NAV_KEYS[0]);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            assert!(m.page == Page::Projects, "the field keeps ⌘← for its cursor");
            ui::search::close(m, window, cx);
            window.focus(&m.focus, cx);
        })
        .unwrap();
        cx.simulate_keystrokes(w.into(), crate::app::NAV_KEYS[0]);
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert!(m.page == Page::Board)).unwrap();
    }

    #[gpui_kit::test]
    fn the_banner_copies_its_text(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| super::copy_text(m, "T4 didn't start: no folder", cx)).unwrap();
        assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("T4 didn't start: no folder"));
    }

    #[gpui_kit::test]
    fn cmd_shift_c_copies_the_open_ref(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.page = Page::Board;
            m.panel = None;
            assert_eq!(super::open_ref(m), None, "nothing open");
            m.page = Page::Goal("G3".into());
            assert_eq!(super::open_ref(m), Some("G3"));
            m.panel = Some(Panel::Task { r: "T12".into(), tab: TaskTab::Log });
            assert_eq!(super::open_ref(m), Some("T12"), "the task panel wins over its goal");
            super::copy_ref(m, cx);
        })
        .unwrap();
        assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("T12"));
    }

    #[gpui_kit::test]
    fn escape_follows_the_web_order(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            m.set_modal(Some(ui::modals::Modal::Note("x".into())), window, cx);
            m.escape(window, cx);
            assert!(m.modal.is_none(), "the dialog closes");
            // Either panel closes, on any page.
            m.panel = Some(Panel::Task { r: "T1".into(), tab: TaskTab::Overview });
            m.escape(window, cx);
            assert!(m.panel.is_none());
            m.page = Page::Goal("G1".into());
            m.panel = Some(Panel::Issue { r: "B1".into() });
            m.escape(window, cx);
            assert!(m.panel.is_none(), "on a goal page the issue closes too");
            m.panel = Some(Panel::Issue { r: "B1".into() });
            m.page = Page::Backlog;
            m.backlog.picked = vec!["B1".into(), "B2".into()];
            m.escape(window, cx);
            assert!(m.panel.is_none(), "on the Backlog page it closes, as on the board");
            assert_eq!(m.backlog.picked.len(), 2, "closing the panel keeps the checked issues");
            m.panel = Some(Panel::Task { r: "T1".into(), tab: TaskTab::Overview });
            m.escape(window, cx);
            assert!(m.panel.is_none() && m.backlog.picked.len() == 2, "a task panel too");
            m.escape(window, cx);
            assert!(m.backlog.picked.is_empty(), "then Esc unchecks them");
            // Then the board's filters (railClear), with the board focused.
            m.page = Page::Board;
            m.filters = crate::app::Filters { project: "webapp".into() };
            m.board.keep = vec!["B1".into()];
            window.focus(&m.focus, cx);
            m.escape(window, cx);
            assert_eq!(m.filters.project, "all");
            assert!(m.board.keep.is_empty());
        })
        .unwrap();
    }

    #[test]
    fn panels_dock_from_1280_wide() {
        assert!(!super::docks(1279.), "narrower, the panel covers the page");
        assert!(super::docks(1280.) && super::docks(1440.), "from 1280 it sits beside the page");
    }

    /// Docked, the issue panel has no scrim: a click on the page reaches the page and the panel stays
    /// (or swaps, on a row). Narrower, the panel covers the page and a click outside closes it.
    #[gpui_kit::test]
    fn a_docked_panel_leaves_the_page_clickable(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton, point, px, size};
        let (w, _rec) = window(cx);
        let vcx = &mut gpui_kit::VisualTestContext::from_window(w.into(), cx);
        let click_page = |vcx: &mut gpui_kit::VisualTestContext| {
            vcx.update(|window, cx| {
                window.refresh();
                drop(window.draw(cx));
            });
            let at = point(px(ui::sidebar::WIDTH + 40.), px(60.));
            vcx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
            vcx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
            settle(vcx);
            w.update(vcx, |m: &mut MainWindow, _, _| m.panel.clone()).unwrap()
        };
        w.update(vcx, |m: &mut MainWindow, _, cx| {
            m.page = Page::Backlog;
            m.open_issue("B1", cx);
        })
        .unwrap();
        settle(vcx);
        vcx.simulate_resize(size(px(1440.), px(900.)));
        assert!(matches!(click_page(vcx), Some(Panel::Issue { .. })), "docked, the page takes the click and the panel stays");

        vcx.simulate_resize(size(px(1100.), px(900.)));
        assert!(click_page(vcx).is_none(), "covering the page, a click outside closes it");
    }

    #[gpui_kit::test]
    fn project_names_include_goal_projects(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            std::rc::Rc::make_mut(&mut m.data.goals).push(json!({"id": 99, "ref": "G99", "name": "x", "project": "Zebra"}));
            std::rc::Rc::make_mut(&mut m.data.goals).push(json!({"id": 98, "ref": "G98", "name": "y", "project": "archived-only", "archived": true}));
            let names = m.project_names();
            assert!(names.contains(&"Zebra".to_string()), "{names:?}");
            assert!(!names.contains(&"archived-only".to_string()));
            let mut sorted = names.clone();
            sorted.sort_by(|a, b| ui::modals::locale_cmp(a, b));
            assert_eq!(names, sorted);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn toasts_stack_and_errors_stay(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.toast("first", false, cx);
            m.toast("second", false, cx);
            assert_eq!(m.toasts.len(), 1, "plain toasts replace each other");
            m.toast("Couldn’t save that.", true, cx);
            m.toast("Couldn’t save that.", true, cx);
            assert_eq!(m.toasts.len(), 2, "a plain toast and one error; the same error shows once");
            m.toast("Couldn’t start it.", true, cx);
            m.toast("Couldn’t stop it.", true, cx);
            m.toast("Couldn’t close it.", true, cx);
            assert_eq!(m.toasts.len(), 3, "at most three");
            assert!(m.toasts.iter().all(|t| t.err), "errors stay when a plain toast comes");
            assert_eq!(m.toasts[0].text, "Couldn’t start it.", "the oldest goes");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn goals_link_opens_the_goals_page(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.open_goals(cx);
            assert_eq!(m.page, Page::Goals);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn idea_links_open_the_ideas_pages_and_another_idea_starts_empty(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| m.open_link("ideas", cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert_eq!(m.page, Page::Ideas);
            assert_eq!(m.ideas.held.rows.len(), 6);
            m.open_link("idea/i1", cx);
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            assert_eq!(m.page, Page::Idea("I1".into()));
            assert_eq!(m.data.idea.as_ref().unwrap()["ref"], "I1");
            m.open_link("ideas/I4", cx);
            assert!(m.data.idea.is_none(), "I1 isn't shown as I4 while it loads");
        })
        .unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.data.idea.as_ref().unwrap()["ref"], "I4")).unwrap();
    }

    #[gpui_kit::test]
    fn releases_page_shows_only_while_a_project_has_releases_on(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Backend as _;
        let (w, rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.open_link("releases", cx);
            assert_eq!(m.page, Page::Releases, "it stays and says releases are off");
            assert!(m.releases_off());
        })
        .unwrap();
        rec.board().post("projects/webapp", json!({"releases": true})).unwrap();
        rec.board().post("releases", json!({"project": "webapp", "name": "v1.0"})).unwrap();
        w.update(cx, |m: &mut MainWindow, _, cx| m.refresh(cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| m.open_link("releases", cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert_eq!(m.page, Page::Releases);
            let card = ui::releases::card(&m.releases.lists["webapp"], crate::fmt::now());
            assert_eq!(card.latest.map(|r| r.name), Some("v1.0".to_string()));
            assert!(m.releases.details.is_empty(), "the overview fetches no releases in full");
        })
        .unwrap();
        // A release link opens its project's page, its newest release in full.
        w.update(cx, |m: &mut MainWindow, _, cx| m.open_link("release/R1", cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert_eq!(m.page, Page::ReleasesOf("webapp".into()));
            let groups = arr(&m.releases.details["R1"], "groups");
            let refs: Vec<&str> = groups.iter().flat_map(|g| arr(g, "tasks")).filter_map(|t| t["ref"].as_str()).collect();
            assert!(refs.contains(&"T1"));
            assert_eq!(m.releases.lists["webapp"]["counts"]["total"], 1);
            assert!(m.releases.details.contains_key("unreleased:webapp"));
            assert!(rec.posts().is_empty());
        })
        .unwrap();
        rec.board().post("projects/webapp", json!({"releases": false})).unwrap();
        w.update(cx, |m: &mut MainWindow, _, cx| m.refresh(cx)).unwrap();
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert_eq!(m.page, Page::ReleasesOf("webapp".into()), "the page stays");
            assert!(m.releases_off(), "and says releases are off");
        })
        .unwrap();
    }

    fn releases_off(m: &mut MainWindow) {
        if let Some(st) = m.data.state.as_mut().map(std::rc::Rc::make_mut) {
            st["releases"] = json!([]);
        }
    }

    #[gpui_kit::test]
    fn cmd_z_undoes_the_newest_toast_with_an_undo(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let (w, rec) = window(cx);
        cx.update(crate::menu_bar::bind_keys);
        let draw = |cx: &mut gpui_kit::TestAppContext| {
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        };
        w.update(cx, |m: &mut MainWindow, window, cx| {
            window.focus(&m.focus, cx);
            assert!(!m.can_undo() && !m.undo_toast(None, cx), "nothing to undo");
            m.toast_undo("Marked H4 done", "tasks/H4/owner-reopen", cx);
            m.toast("Saved", true, cx);
        })
        .unwrap();
        draw(cx);
        cx.simulate_keystrokes(w.into(), "secondary-z");
        settle(cx);
        assert_eq!(rec.last("tasks/H4/owner-reopen"), Some(json!({})));
        w.update(cx, |m: &mut MainWindow, _, _| {
            assert!(!m.can_undo(), "its toast went with it");
            assert!(m.toasts.iter().any(|t| t.err && t.text.contains("Saved")), "the error stays");
        })
        .unwrap();
        draw(cx);
        cx.simulate_keystrokes(w.into(), "secondary-z");
        settle(cx);
        assert_eq!(rec.posts.lock().unwrap().iter().filter(|(p, _)| p == "tasks/H4/owner-reopen").count(), 1, "once");
    }

    #[gpui_kit::test]
    fn the_number_keys_follow_the_sidebar(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| window.focus(&m.focus, cx)).unwrap();
        for (key, page) in [("secondary-4", Page::Backlog), ("secondary-5", Page::Ideas), ("secondary-6", Page::Days), ("secondary-7", Page::Days), ("secondary-2", Page::Projects)] {
            cx.simulate_keystrokes(w.into(), key);
            settle(cx);
            w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.page, page, "{key}; ⌘7 sleeps while the sidebar hides Releases")).unwrap();
        }
        cx.simulate_keystrokes(w.into(), "secondary-[");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.page, Page::Days, "⌘[ goes back, past Releases while it's off")).unwrap();
        cx.simulate_keystrokes(w.into(), "secondary-]");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.page, Page::Projects, "⌘] goes forward")).unwrap();
        cx.simulate_keystrokes(w.into(), "secondary-n");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert!(matches!(m.modal, Some(ui::modals::Modal::NewIdea)), "⌘N opens New idea")).unwrap();
        w.update(cx, |m: &mut MainWindow, window, cx| {
            let f = m.ideas.form.as_ref().unwrap();
            f.title.set_text("Dark mode", cx);
            window.focus(&f.detail.focus, cx);
        })
        .unwrap();
        {
            use gpui_kit::AppContext as _;
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }
        cx.simulate_keystrokes(w.into(), "secondary-n");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            let f = m.ideas.form.as_ref().unwrap();
            assert_eq!(f.title.text(cx), "Dark mode", "⌘N again keeps the draft");
            assert!(f.title.focus.is_focused(window), "and puts focus in Title");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn with_releases_off_back_and_forward_skip_releases(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            releases_off(m);
            assert!(m.releases_off());
            m.go(Page::Releases, cx);
            assert_eq!(m.page, Page::Releases, "the page stays and says why");
            m.go(Page::Projects, cx);
            m.go_back(cx);
            assert_eq!(m.page, Page::Board, "Back skips Releases");
            assert!(!m.can_go_back());
            m.go_forward(cx);
            assert_eq!(m.page, Page::Projects, "so does Forward");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_release_link_before_the_board_answers_lands_on_releases(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, _, cx| {
            m.data.state = None;
            m.open_link("taskboard://release/R1", cx);
            assert!(matches!(m.page, Page::Releases | Page::ReleasesOf(_)), "not Needs you: {:?}", m.page);
            releases_off(m);
            m.go(Page::Board, cx);
            m.open_link("taskboard://release/R1", cx);
            assert_eq!(m.page, Page::Releases, "with releases off it lands where it says why");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn cmd_k_over_new_idea_keeps_the_draft_and_opens_search(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            ui::ideas::open_form(m, window, cx);
            let f = m.ideas.form.as_ref().unwrap();
            f.title.set_text("Dark mode", cx);
            window.focus(&f.title.focus, cx);
        })
        .unwrap();
        {
            use gpui_kit::AppContext as _;
            cx.update_window(w.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }
        cx.simulate_keystrokes(w.into(), "secondary-k");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            assert!(matches!(m.modal, Some(ui::modals::Modal::Search)), "⌘K opens search in the dialog's place");
            assert!(m.idea_toast.is_some_and(|at| m.toasts.iter().any(|t| t.at == at)), "a toast offers the draft back");
            assert_eq!(m.toasts.iter().filter(|t| t.text == "Idea draft kept").count(), 1, "said once");
            m.new_idea(window, cx);
            assert_eq!(m.ideas.form.as_ref().unwrap().title.text(cx), "Dark mode", "the draft is kept");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn brackets_step_days_a_week(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            m.go(Page::Days, cx);
            window.focus(&m.focus, cx);
        })
        .unwrap();
        settle(cx);
        let today = w.update(cx, |m: &mut MainWindow, _, _| m.data.days.clone().and_then(|d| m.days.view(&d)).map(|v| v.today)).unwrap().expect("Days loaded");
        cx.simulate_keystrokes(w.into(), "[");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.days.date, Some(today - chrono::Duration::days(7)), "[ is a week earlier")).unwrap();
        cx.simulate_keystrokes(w.into(), "]");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.days.date, None, "] is back to today")).unwrap();
        cx.simulate_keystrokes(w.into(), "]");
        settle(cx);
        w.update(cx, |m: &mut MainWindow, _, _| assert_eq!(m.days.date, None, "nothing after today")).unwrap();
    }

    #[gpui_kit::test]
    fn a_link_closes_a_dialog_and_keeps_the_idea_draft(cx: &mut gpui_kit::TestAppContext) {
        let (w, _rec) = window(cx);
        w.update(cx, |m: &mut MainWindow, window, cx| {
            ui::ideas::open_form(m, window, cx);
            m.ideas.form.as_ref().unwrap().title.set_text("Dark mode", cx);
            m.arrive("taskboard://goal/G1", window, cx);
            assert!(m.modal.is_none(), "the dialog closes first");
            assert!(m.idea_toast.is_some_and(|at| m.toasts.iter().any(|t| t.at == at)), "a toast offers the draft back");
            m.new_idea(window, cx);
            assert!(matches!(m.modal, Some(ui::modals::Modal::NewIdea)));
            assert_eq!(m.ideas.form.as_ref().unwrap().title.text(cx), "Dark mode", "the draft is kept");
        })
        .unwrap();
    }
}
