//! `POST /report`: what the hooks and `tb` tell the board.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

use crate::app::App;
use crate::util::*;
use crate::{blocks, board, deliver, estimate, fields, handoff, hooks, lines, midna, ops, p, prflow, projects, screen, steps, transcript, waitsfor};

static MARKER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[task-board:[Tt](\d+)\]").unwrap());
static COMMIT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\[[^\]]+\]\s+(.+)$").unwrap());
/// An API error that means the Mac lost its connection, not that the API refused.
static NETWORK_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)connection error|unable to connect|network|offline|timed? ?out|fetch failed|socket hang up|ECONN|ENOTFOUND|ETIMEDOUT|EAI_AGAIN|ENETUNREACH|EHOSTUNREACH").unwrap()
});
/// A usage limit, in a StopFailure's details ("You've hit your session limit · resets 12:50pm").
static LIMIT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\byou(?:'|’)ve hit your (?:\w+ )?limit\b").unwrap());
/// A git commit or push, as `hook.commit` reports it; and the folder it names with `-C`, or the `cd`s before it.
static GIT_WORK_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bgit\b(?:\s+(?:-[Cc]\s+\S+|--?[\w-]+(?:=\S+)?))*\s+(?:commit|push)\b").unwrap());
static GIT_DIR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s-C\s+([^\s;&|)]+)").unwrap());
static CD_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?:^|&&|;|\|\||\()\s*cd\s+([^\s;&|)]+)").unwrap());
static LEADING_MARKER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*\[task-board:[TJ]\d+\]\s*").unwrap());

pub struct Report<'a> {
    pub app: &'a App,
    pub body: Value,
    pub event: String,
    pub sid: Option<String>,
    pub claude: Option<String>,
    pub cwd: Option<String>,
    pub git: Row,
    /// For a commit or push run in another checkout (`cd <dir> &&`, `git -C <dir>`): that checkout's git.
    pub work_git: Row,
    pub spooled: bool,
    pub at: String,
    pub waiting_on_background: bool,
    pub stalled: bool,
    /// The head of the task's branch, committed but with no PR yet, when the owner's own turn left it so.
    pub unshipped: Option<String>,
    pub screened: Option<Value>,
    /// The task a `tb question` was held on while it was screened, and the hold's id (`hold_question`).
    pub asking: Option<(i64, String)>,
    /// Background commands still running in the transcript, read before the transaction.
    pub background: transcript::Background,
    /// The files the turn edited, read before the transaction for a stop on a terminal with no task.
    pub turn_files: Vec<String>,
    /// When that turn started.
    pub turn_at: Option<String>,
    /// The checkout the turn committed in and the commit's subject, when the reflog shows a commit.
    pub turn_commit: Option<(String, String)>,
    /// What Midna knew of how a terminal that ended for no reason Claude named went, read before the transaction.
    pub exit_detail: Option<String>,
    /// This terminal's move on to a next task whose worktree slot is claimed after the transaction.
    pub line_later: std::cell::RefCell<Option<lines::Later>>,
}

fn s_of(v: &Value, k: &str) -> Option<String> {
    match v.get(k) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

impl<'a> Report<'a> {
    pub fn new(app: &'a App, body: Value, spooled: bool) -> Self {
        let at = if spooled { s_of(&body, "at").unwrap_or_else(now_iso) } else { now_iso() };
        Report {
            app,
            event: s_of(&body, "event").unwrap_or_default(),
            sid: s_of(&body, "session"),
            claude: s_of(&body, "claude_session"),
            cwd: s_of(&body, "cwd"),
            git: body.get("git").and_then(|g| g.as_object()).cloned().unwrap_or_default(),
            work_git: body.get("work_git").and_then(|g| g.as_object()).cloned().unwrap_or_default(),
            body,
            spooled,
            at,
            waiting_on_background: false,
            stalled: false,
            unshipped: None,
            screened: None,
            asking: None,
            background: transcript::Background::default(),
            turn_files: vec![],
            turn_at: None,
            turn_commit: None,
            exit_detail: None,
            line_later: std::cell::RefCell::new(None),
        }
    }

    fn sid(&self) -> Option<&str> {
        self.sid.as_deref()
    }

    /// The terminal's name, as a session's own report gives it. A `tb` report's `name` is what it's about
    /// (a step, a goal), never the terminal's.
    fn terminal_name(&self) -> Option<&str> {
        if self.event.starts_with("tb.") {
            return None;
        }
        self.body.get("name").and_then(|v| v.as_str())
    }

    pub fn name(&self) -> String {
        board::session_name(self.app, self.sid(), self.terminal_name())
    }

    fn b(&self, k: &str) -> String {
        body_str(&self.body, k)
    }

    fn log(&self, task_id: i64, kind: &str, text: &str, data: Option<Value>) -> Result<i64> {
        board::log_event_full(self.app, task_id, &self.name(), kind, text, data, Some(&self.at))
    }

    pub fn task(&self) -> Result<Option<Row>> {
        let explicit = self.body.get("task").cloned().unwrap_or(Value::Null);
        if !explicit.is_null() && explicit != "" {
            let id = need_ref(&explicit, "task")?;
            return board::get_task(self.app, id).map(Some);
        }
        board::task_for_session(self.app, self.sid())
    }

    fn touch_session(&self, alive: bool) -> Result<()> {
        let Some(sid) = self.sid() else { return Ok(()) };
        let app = self.app;
        let cur = board::get_session(app, Some(sid))?;
        let mut f = fields!["seen_at" => now_iso(), "last_activity" => self.at];
        if let Some(b) = self.git.s("branch").filter(|b| !b.is_empty()) {
            f.push(("branch", json!(b)));
        }
        if let Some(u) = self.git.i("uncommitted") {
            f.push(("dirty", json!(u)));
        }
        if let Some(c) = &self.claude {
            f.push(("claude_session_id", json!(c)));
        }
        if let Some(n) = self.terminal_name().filter(|n| !n.is_empty()) {
            f.push(("name", json!(n)));
            board::note_rename(app, cur.as_ref(), Some(n))?;
        }
        if cur.as_ref().map(|c| c.s("source") != Some("midna")).unwrap_or(true) {
            if let Some(cwd) = &self.cwd {
                if !cur.as_ref().map(|c| has(c.s("project"))).unwrap_or(false) {
                    let project = projects::project_for_path(app, Some(cwd))?;
                    let path = projects::project_path(app, project.as_deref())?.unwrap_or_else(|| cwd.clone());
                    f.push(("project", json!(project)));
                    f.push(("project_path", json!(path)));
                }
            }
        }
        if alive {
            f.push(("missed", json!(0)));
            if cur.as_ref().map(|c| c.s("status") == Some("gone")).unwrap_or(false) {
                f.push(("status", json!("idle")));
                f.push(("gone_at", Value::Null));
            }
        }
        if cur.is_some() {
            app.db.update("sessions", &json!(sid), f)?;
        } else {
            f.extend(fields!["source" => "hook", "agent" => "claude"]);
            board::upsert_session(app, sid, f)?;
        }
        Ok(())
    }

    fn set_session_status(&self, status: &str) -> Result<()> {
        if let Some(sid) = self.sid() {
            self.app.db.x("UPDATE sessions SET status = ? WHERE id = ? AND status != 'gone'", p![status, sid])?;
        }
        Ok(())
    }

    /// Saves how many background commands and agents the turn that just ended left running, so the
    /// terminal shows it's waiting on them rather than idle. It's newer than what Midna last listed,
    /// so it stands until Midna's next sync says.
    fn note_background(&self, running: transcript::Background) -> Result<()> {
        if let Some(sid) = self.sid() {
            self.app.db.x(
                "UPDATE sessions SET background = ?, background_agents = ?, background_at = ?, \
                 live_background = NULL, live_background_agents = NULL WHERE id = ?",
                p![running.total() as i64, running.agents as i64, now_iso(), sid],
            )?;
        }
        Ok(())
    }

    /// Where this hook's work happens: for a git commit or push, the folder it runs in; else the cwd.
    fn place(&self) -> Option<String> {
        let cwd = self.cwd.as_deref()?;
        let git = (self.event == "hook.commit").then(|| git_place(&self.b("command"), cwd)).flatten();
        Some(git.unwrap_or_else(|| cwd.to_string()))
    }

    /// Whether this hook's work is in the task's project (under its folder, or in its repository: a
    /// worktree beside it), out of it in a folder no repository holds, or in another repository.
    fn spot(&self, t: &Row) -> Result<Spot> {
        let (Some(place), Some(project)) = (self.place(), t.s("project").filter(|p| !p.is_empty())) else { return Ok(Spot::Home) };
        if projects::project_for_path(self.app, Some(&place))?.as_deref() == Some(project) {
            return Ok(Spot::Home);
        }
        let Some((common, top)) = repo_of(&place) else { return Ok(Spot::Loose) };
        let home = projects::project_path(self.app, Some(project))?.and_then(|h| repo_of(&h));
        // A repository that holds the project's (a home-folder dotfiles one) isn't another project's.
        if home.is_some_and(|(hc, ht)| hc == common || ht.starts_with(&top)) {
            return Ok(Spot::Home);
        }
        Ok(Spot::Repo(top))
    }

    fn elsewhere(&self, t: &Row) -> Result<bool> {
        Ok(!matches!(self.spot(t)?, Spot::Home))
    }

    /// Marks the task the first time a hook shows its work in another repository: an event, the mark
    /// its card shows, and an alert for the owner. Work back in the project clears them.
    fn track_outside(&self, t: &Row, ctx: &mut Row) -> Result<()> {
        let project = t.st("project");
        match self.spot(t)? {
            Spot::Repo(top) => {
                if ctx.get("outside").and_then(|o| o["path"].as_str()) == Some(top.as_str()) {
                    return Ok(());
                }
                let first = !ctx.contains_key("outside");
                ctx.insert("outside".into(), json!({"at": self.at, "path": top, "project": project}));
                self.log(t.id(), "outside", &format!("Working in {top}, outside {project}"), Some(json!({"path": top})))?;
                if first {
                    let text = format!("{}: working in {top}, outside {project}. The board doesn't track that work.", rf("task", t.id()));
                    crate::dispatch::add_alert_keyed(self.app, &text, Some(t.id()), t.i("goal_id"), &outside_key(t.id()))?;
                }
            }
            Spot::Home if ctx.remove("outside").is_some() => {
                self.log(t.id(), "outside", &format!("Back in {project}"), None)?;
                crate::dispatch::clear_alert_key(self.app, &outside_key(t.id()))?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A hook from inside another open task's worktree: not this task's place.
    fn in_other_task(&self, t: &Row) -> Result<bool> {
        match &self.cwd {
            Some(cwd) => Ok(crate::worktrees::owner(self.app, cwd, t)?.is_some()),
            None => Ok(false),
        }
    }

    fn away(&self, t: &Row) -> Result<bool> {
        Ok(self.elsewhere(t)? || self.in_other_task(t)?)
    }

    /// The checkout a commit or push ran in when it isn't the terminal's own.
    fn commit_elsewhere(&self) -> Option<String> {
        if self.event != "hook.commit" {
            return None;
        }
        let cwd = self.cwd.as_deref()?;
        let dir = git_place(&self.b("command"), cwd)?;
        let top = |d: &str| repo_of(d).map(|(_, top)| top);
        (top(&dir)? != top(cwd)?).then_some(dir)
    }

    /// The task last committed in another checkout that's still there: the terminal's folder (a shared
    /// checkout, maybe on another task's branch) doesn't say where its work is.
    fn works_elsewhere(&self, w: &serde_json::Map<String, Value>) -> bool {
        let Some(home) = w.get("committed_in").and_then(|v| v.as_str()).filter(|d| std::path::Path::new(d).is_dir()) else { return false };
        self.cwd.as_deref().and_then(repo_of).is_some_and(|(_, top)| top != home)
    }

    /// Points the branch the task works on at the branch its PR goes into when it tracks another, so
    /// a pull from its upstream doesn't rebase it off its base (`upstream`).
    fn mend_upstream(&self, t: &Row) -> Result<()> {
        if self.away(t)? {
            return Ok(());
        }
        let Some(dir) = self.place() else { return Ok(()) };
        // A branch it can't mend doesn't hold up the hook.
        if let Some(text) = crate::upstream::mend(self.app, t, &dir).ok().flatten() {
            self.log(t.id(), "commit", &text, None)?;
        }
        Ok(())
    }

    fn update_where(&self, t: &Row, turn: bool) -> Result<Row> {
        let mut ctx = board::task_context(t);
        let mut w = ctx.get("where").and_then(|v| v.as_object()).cloned().unwrap_or_default();
        let away = self.away(t)?;
        self.track_outside(t, &mut ctx)?;
        let elsewhere = self.commit_elsewhere();
        let commit = self.event == "hook.commit";
        if !away && (commit || !self.works_elsewhere(&w)) {
            let (git, dir) = match &elsewhere {
                Some(d) => (&self.work_git, Some(d)),
                None => (&self.git, self.cwd.as_ref()),
            };
            if let Some(b) = git.s("branch").filter(|s| !s.is_empty()) {
                w.insert("branch".into(), json!(b));
            }
            if let Some(c) = git.s("commit").filter(|s| !s.is_empty()) {
                w.insert("last_commit".into(), json!(c));
            }
            if let Some(c) = git.s("sha").filter(|s| !s.is_empty()) {
                w.insert("sha".into(), json!(c));
            }
            if let Some(u) = git.i("uncommitted") {
                w.insert("uncommitted".into(), json!(u));
            }
            if let Some(d) = dir {
                w.insert("worktree".into(), json!(d));
                if let Some((_, top)) = repo_of(d).filter(|_| commit) {
                    w.insert("committed_in".into(), json!(top));
                    // The branch its work is on: the PR's head, whatever the terminal's checkout is on later.
                    if let Some(b) = git.s("branch").filter(|s| !s.is_empty()) {
                        w.insert("committed_branch".into(), json!(b));
                    }
                }
            }
        }
        if let Some(c) = &self.claude {
            w.insert("conversation".into(), json!(c));
        }
        ctx.insert("where".into(), Value::Object(w));
        if turn {
            let n = ctx.i("turns").unwrap_or(0) + 1;
            ctx.insert("turns".into(), json!(n));
        }
        ctx.insert("saved_at".into(), json!(now_iso()));
        board::save_context(self.app, t.id(), &ctx, false)?;
        Ok(ctx)
    }

    fn sent(&self, t: &Row) -> Result<()> {
        if let Some(sid) = self.sid() {
            self.app.db.x("UPDATE sessions SET ctx_task = ?, ctx_version = ? WHERE id = ?", p![t.id(), t.v("ctx_version"), sid])?;
        }
        Ok(())
    }

    fn needs_context(&self, t: &Row) -> Result<bool> {
        let Some(s) = board::get_session(self.app, self.sid())? else { return Ok(true) };
        Ok(s.i("ctx_task") != Some(t.id()) || s.i0("ctx_version") < t.i("ctx_version").unwrap_or(1))
    }

    fn handoff_for(&self, t: &Row) -> Result<String> {
        let t = board::get_task(self.app, t.id())?;
        self.sent(&t)?;
        handoff::build_starting(self.app, t.id())
    }
}

enum Spot {
    Home,
    Loose,
    Repo(String),
}

/// The alert key for a task's work outside its project.
fn outside_key(task: i64) -> String {
    format!("outside:{}", rf("task", task))
}

/// The folder a git commit or push in `cmd` runs in: from `cwd`, through each `cd <dir>` before it,
/// then its `git -C <dir>`. None when it names no folder, or `cmd` has no commit or push.
pub fn git_place(cmd: &str, cwd: &str) -> Option<String> {
    let git = GIT_WORK_RE.find(cmd)?;
    let cds: Vec<_> = CD_RE.captures_iter(&cmd[..git.start()]).collect();
    let at = cds.iter().fold(cwd.to_string(), |at, c| resolve(&at, &c[1]));
    match GIT_DIR_RE.captures(git.as_str()) {
        Some(dir) => Some(resolve(&at, &dir[1])),
        None => (!cds.is_empty()).then_some(at),
    }
}

/// The folder `cmd` ends up in: `cwd`, through each `cd <dir>` in it.
pub fn cd_place(cmd: &str, cwd: &str) -> String {
    CD_RE.captures_iter(cmd).fold(cwd.to_string(), |at, c| resolve(&at, &c[1]))
}

/// `p` (quoted, `~/…` or relative) as a plain absolute path from `cwd`.
fn resolve(cwd: &str, p: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let p = p.trim_matches(['"', '\'']);
    let p = crate::util::expand_home(p).to_string_lossy().into_owned();
    let mut out = PathBuf::new();
    for c in Path::new(cwd).join(p).components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out.to_string_lossy().into_owned()
}

/// A folder's repository: its shared git folder (one for all its worktrees) and its top folder. None
/// outside one. A repository stays one, so what's found is kept.
fn repo_of(dir: &str) -> Option<(String, String)> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static KNOWN: Lazy<Mutex<HashMap<String, (String, String)>>> = Lazy::new(Default::default);
    if let Some(r) = KNOWN.lock().ok()?.get(dir) {
        return Some(r.clone());
    }
    let mut at = std::path::Path::new(dir);
    while !at.is_dir() {
        at = at.parent()?;
    }
    let git = crate::proc::which("git")?;
    let args: Vec<String> = ["-C", &at.to_string_lossy(), "rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out = crate::proc::run(&git, &args, None, 10.0).ok().filter(|o| o.code == Some(0))?;
    let mut lines = out.stdout.lines().map(|l| {
        let p = std::path::PathBuf::from(l.trim());
        crate::util::canonical(&p).unwrap_or(p).to_string_lossy().into_owned()
    });
    let found = (lines.next()?, lines.next()?);
    KNOWN.lock().ok()?.insert(dir.to_string(), found.clone());
    Some(found)
}

pub fn ok(task: Option<&Row>, context: Option<String>) -> Value {
    let mut out = json!({"ok": true, "task": task.map(|t| json!(rf("task", t.id()))).unwrap_or(Value::Null)});
    if let Some(c) = context.filter(|c| !c.is_empty()) {
        out["context"] = json!(c);
    }
    out
}

fn with(mut v: Value, extra: Value) -> Value {
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    v
}

fn store_plugin(r: &Report) -> Result<()> {
    let tb = r.b("tb_path");
    if !tb.is_empty() {
        r.app.db.set_setting("tb_path", Some(&tb))?;
    }
    let v = r.b("plugin_version");
    if !v.is_empty() {
        r.app.db.set_setting("plugin_version", Some(&v))?;
    }
    Ok(())
}

/// SessionStart sources that mean a new Claude process: the old one's background work died with it.
const NEW_PROCESS_SOURCES: &[&str] = &["startup", "resume"];

fn on_session_start(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    store_plugin(r)?;
    if NEW_PROCESS_SOURCES.contains(&r.b("source").as_str()) {
        r.note_background(transcript::Background::default())?;
        // A new process loads its hooks afresh: until they send a call's end, they may not stamp calls.
        if let Some(sid) = r.sid().filter(|_| !r.spooled) {
            app.db.x("UPDATE sessions SET tool_ends = 0 WHERE id = ?", p![sid])?;
        }
    }
    if matches!(r.b("source").as_str(), "startup" | "clear") {
        // A new conversation in this terminal starts its count of compactions over.
        app.db.x("UPDATE sessions SET compactions = 0 WHERE id = ? AND compactions > 0", p![r.sid()])?;
    }
    // Claude restarted in place and resumed: the terminal keeps its task rather than a new one starting.
    if let Some(sid) = r.sid().filter(|_| r.b("source") == "resume") {
        if r.task()?.is_none() {
            if let Some(t) = board::restarting_here(app, sid, r.claude.as_deref())? {
                if let Err(why) = board::claim(app, &t, sid, r.claude.as_deref(), None, "Terminal came back (resume)", false)? {
                    app.info(format!("{sid} couldn't take back {}: {why}", rf("task", t.id())));
                }
            }
        }
    }
    let Some(t) = r.task()? else {
        if crate::jira_desk::is_desk(app, r.sid())? {
            return Ok(ok(None, Some(crate::jira_desk::intro(app))));
        }
        if crate::review_triage::is_triage(app, r.sid())? {
            return Ok(ok(None, Some(crate::review_triage::intro(app, r.sid())?)));
        }
        let s = board::get_session(app, r.sid())?;
        let mut c = handoff::no_task_line(app, s.as_ref().and_then(|s| s.s("project")))?;
        let waiting = r.sid().map(|sid| lines::summary(app, sid)).transpose()?.unwrap_or_default();
        if !waiting.is_empty() {
            c = format!("{c}\n{waiting} tb switch T<n> takes one.");
        }
        return Ok(ok(None, Some(c)));
    };
    if let (Some(c), true) = (&r.claude, t.s("session_id") == r.sid()) {
        board::update_task(app, t.id(), fields!["claude_session_id" => c])?;
    }
    if t.b("lost") && t.s("session_id") == r.sid() {
        let src = r.b("source");
        board::set_working(app, &t, &r.name(), Some(&format!("Terminal came back ({})", if src.is_empty() { "restart" } else { &src })))?;
    }
    r.set_session_status(if t.s("status") == Some("working") { "working" } else { "idle" })?;
    if t.s("session_id") == r.sid() {
        r.mend_upstream(&t)?;
    }
    let mut ctx = r.handoff_for(&t)?;
    if let Some(sid) = r.sid().filter(|s| t.s("session_id") == Some(*s)) {
        let waiting = lines::summary(app, sid)?;
        if !waiting.is_empty() {
            ctx = format!("{ctx}\n\n{waiting}");
        }
    }
    Ok(ok(Some(&t), Some(ctx)))
}

/// Why a running task needs the owner only until its terminal carries on: a permission prompt or an
/// idle prompt, or an API error. Any prompt, the turn's end, or Midna seeing it work again clears it.
/// A task that missed the time it parked itself until (`wait_until.rs`) is one too.
pub const UNTIL_IT_CARRIES_ON: [&str; 4] = ["attention", "offline", "api_error", crate::wait_until::OVERDUE];

fn back_to_work(r: &Report, t: &Row, prompt: Option<&str>) -> Result<()> {
    if t.s("status") != Some("needs") || t.b("lost") {
        return Ok(());
    }
    let reason = t.st("needs_reason");
    if UNTIL_IT_CARRIES_ON.contains(&reason.as_str()) || (reason == "question" && (prompt.map(|p| !p.is_empty()).unwrap_or(false) || has(t.s("answered_at")))) {
        let text = if has(t.s("answered_at")) { "Back to work after your answer" } else { "Back to work" };
        board::set_working(r.app, t, &r.name(), Some(text))?;
    }
    Ok(())
}

fn on_prompt(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    // A turn starts (a task-notification waking it is one): its own end recounts what's running.
    r.note_background(transcript::Background::default())?;
    let prompt = r.body.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let m = MARKER_RE.captures(&prompt).and_then(|c| c[1].parse::<i64>().ok());
    // A turn on a task that parked itself until a set time is the one it waited for.
    if let Some(t) = board::task_for_session(app, r.sid())? {
        crate::wait_until::resume(app, &t, &r.name(), "Back from waiting: a turn started")?;
    }
    if let Some(sid) = r.sid() {
        app.db.x("UPDATE sessions SET board_prompt = ? WHERE id = ?", p![m.is_some() as i64, sid])?;
        if !r.spooled {
            let tree = r.body.get("tree").filter(|t| t.is_object()).map(jdumps);
            // A hook that stamps each Bash and subagent call says so: its turn starts with no windows.
            let windows = as_bool(r.body.get("tool_windows"), false).then(|| jdumps(&json!({"calls": {}, "files": [], "commit": null})));
            app.db.x("UPDATE sessions SET turn_tree = ?, turn_windows = ? WHERE id = ?", p![tree, windows, sid])?;
        }
    }
    if let Some(n) = m {
        let t = board::find_task(app, Some(n))?;
        let mine = board::task_for_session(app, r.sid())?;
        let handed_over = prompt.contains("You are picking up") || prompt.trim_end().ends_with("] continue");
        let free = mine.as_ref().map(|m| Some(m.id()) == t.as_ref().map(|t| t.id())).unwrap_or(true) || handed_over;
        if let Some(t) = &t {
            if t.s("status") == Some("done") && (prflow::waking(app, t)? || prflow::visit_terminal(app, t, r.sid().unwrap_or(""))?) {
                prflow::picked_up(app, t, r.sid().unwrap_or(""), &r.name())?;
                prflow::resumed(app, &board::get_task(app, t.id())?)?;
                r.set_session_status("working")?;
                return Ok(ok(Some(t), None));
            }
            let already = t.s("session_id") == r.sid() && matches!(t.s("status"), Some("working") | Some("needs")) && !t.b("lost");
            if free && !already {
                if let Some(sid) = r.sid.clone() {
                    if let Err(why) = board::claim(app, t, &sid, r.claude.as_deref(), None, "Picked up", false)? {
                        return Ok(ok(None, Some(format!("Task board: {why} Ask {} before working on it.", app.cfg.owner))));
                    }
                    crate::wait_until::resume(app, &board::get_task(app, t.id())?, &r.name(), "Back from waiting: a turn started")?;
                    let t = board::get_task(app, t.id())?;
                    r.set_session_status("working")?;
                    if handoff::is_full_handoff(&prompt, t.id()) {
                        r.sent(&t)?;
                        return Ok(ok(Some(&t), None));
                    }
                    // A new terminal's SessionStart may have sent it already: the handoff goes once.
                    let c = if r.needs_context(&t)? { Some(r.handoff_for(&t)?) } else { None };
                    return Ok(ok(Some(&t), c));
                }
            }
        }
    }
    let Some(t) = r.task()? else {
        // Its stop marked it idle: working again shows a reply answer held for that stop it moved on.
        if !r.spooled {
            r.set_session_status("working")?;
        }
        if let Some(v) = prflow::visited_by(app, r.sid().unwrap_or(""))? {
            prflow::resumed(app, &v)?;
        }
        return Ok(ok(None, None));
    };
    r.set_session_status("working")?;
    if t.s("session_id") == r.sid() && t.b("lost") {
        board::set_working(app, &t, &r.name(), Some("Terminal came back"))?;
    }
    if t.s("status") == Some("done") {
        return Ok(ok(Some(&t), None));
    }
    back_to_work(r, &board::get_task(app, t.id())?, Some(&prompt))?;
    let t = board::get_task(app, t.id())?;
    let mut ctx = if r.needs_context(&t)? { vec![r.handoff_for(&t)?] } else { vec![] };
    if m.is_none() && owners_ask(&prompt) {
        if let Some(sid) = r.sid() {
            ctx.push(lines::split_check(app, &t, sid)?);
        }
    }
    Ok(ok(Some(&t), Some(ctx.join("\n\n"))))
}

/// Whether a prompt is an ask the owner typed (not a slash command, the board's words, or a tool's tags).
fn owners_ask(prompt: &str) -> bool {
    let p = LEADING_MARKER_RE.replace(prompt, "").trim().to_string();
    // The plugin's start command is the owner's word ([`crate::startword::start_command`]).
    let command = (p.starts_with('/') || p.starts_with('<')) && crate::startword::start_command(&p).is_some();
    !p.is_empty() && (command || (!p.starts_with('/') && !p.starts_with('<'))) && !p.starts_with("[task-board")
}

fn ledger_files(app: &App, sid: &str, task_id: i64, event_id: i64) -> Result<()> {
    let Some(s) = board::get_session(app, Some(sid))? else { return Ok(()) };
    let Some(turn) = transcript::last_turn(app, &s) else { return Ok(()) };
    if turn.files.is_empty() {
        return Ok(());
    }
    app.db.tx(|| {
        let Some(t) = board::find_task(app, Some(task_id))? else { return Ok(()) };
        let mut ctx = board::task_context(&t);
        let mut files: Vec<String> = ctx
            .get("files")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        for f in &turn.files {
            files.retain(|x| x != f);
            files.push(f.clone());
        }
        let n = files.len();
        if n > 100 {
            files.drain(..n - 100);
        }
        ctx.insert("files".into(), json!(files));
        board::save_context(app, task_id, &ctx, false)?;
        app.db.x(
            "UPDATE events SET data = ? WHERE id = ?",
            p![jdumps(&json!({"files": turn.files, "turn": ctx.get("turns")})), event_id],
        )?;
        Ok(())
    })
}

fn on_stop(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    if let Some(sid) = r.sid().filter(|_| !r.spooled) {
        // The prompt's stamp was this turn's: a later Stop with no prompt between has nothing to diff.
        app.db.x("UPDATE sessions SET turn_tree = NULL, turn_windows = NULL WHERE id = ?", p![sid])?;
    }
    r.set_session_status("idle")?;
    r.note_background(r.background)?;
    let Some(t) = r.task()? else {
        if let Some(ask) = changed_with_no_task(r)? {
            r.set_session_status("working")?;
            return Ok(with(ok(None, None), json!({"block": ask})));
        }
        // A PR visit that ended its turn to wait on its own background command or agent hasn't stopped:
        // it carries on when that work reports back, in the slot it's running in.
        if r.background.total() > 0 {
            return Ok(ok(prflow::visited_by(app, r.sid().unwrap_or(""))?.as_ref(), None));
        }
        screen_no_task_reply(r)?;
        return pr_visit_paused(r, &one_line(&r.b("last_message"), 500));
    };
    let msg = clip(&r.b("last_message"), 2000);
    let mut sentence = first_sentence(&msg, 200);
    if sentence.is_empty() {
        sentence = "Turn finished".into();
    }
    let ctx = r.update_where(&t, true)?;
    let eid = r.log(t.id(), "turn", &sentence, Some(json!({"turn": ctx.get("turns")})))?;
    back_to_work(r, &board::get_task(app, t.id())?, None)?;
    let t = board::get_task(app, t.id())?;
    if matches!(t.s("status"), Some("working") | Some("queued")) && sentence != "Turn finished" {
        board::update_task(app, t.id(), fields!["latest" => one_line(&sentence, 200)])?;
    }
    if let Some(pr) = find_pr(&msg).filter(|_| crate::projects::task_ships_pr(app, &t).unwrap_or(false)) {
        prflow::link_pr(app, &t, &pr, &r.name())?;
    }
    r.stalled = stalled(r, &t)?;
    // Parked until a set time (`tb wait-until`): its turn ends on purpose, with nothing for the owner.
    let parked = crate::wait_until::waiting(&t);
    if parked {
        r.stalled = false;
        r.unshipped = None;
    }
    let reply_end = { let end = r.b("last_message_end"); if end.trim().is_empty() { r.b("last_message") } else { end } };
    let waited = if parked { None } else { waits_in_reply(r, &t, &reply_end)? };
    // Its reply says it waits until a set time it never parked on: not a question for the owner either.
    let waited = match waited {
        None if !parked => parks_in_reply(r, &t, &reply_end)?,
        w => w,
    };
    let caught = waited.is_some() || parked;
    let asked = ends_on_question(&reply_end).filter(|_| !caught && !r.spooled && t.s("status") == Some("working"));
    if asked.is_some() || idle_on(r, &t)? != Some(false) {
        r.unshipped = None;
    }
    let whole = { let all = r.b("reply"); if all.trim().is_empty() { r.b("last_message") } else { all } };
    let buried = asked
        .is_none()
        .then(|| crate::buried::buried_question(&whole, &reply_end))
        .flatten()
        .filter(|_| !caught && !r.spooled && t.s("status") == Some("working") && !t.b("lost") && !as_bool(r.body.get("stop_hook_active"), false) && crate::buried::on(app));
    if buried.is_some() {
        // Sent back to ask it properly: the board's carry-on or ship nudge waits for the turn's real end.
        r.stalled = false;
        r.unshipped = None;
        r.set_session_status("working")?;
    }
    if let (Some(asked), Some(sid)) = (asked, r.sid.clone()) {
        // The turn ended by asking the owner something in its reply: it's waiting, not stalled.
        r.stalled = false;
        let (tid, name) = (t.id(), r.name());
        app.queue_ai(Box::new(move |a: &App| {
            if let Err(e) = screen_reply(a, tid, &sid, &name, &asked) {
                a.info(format!("reply question: {e}"));
            }
        }));
    }
    if let Some(sid) = r.sid.clone() {
        let tid = t.id();
        app.defer(Box::new(move |a: &App| {
            if let Err(e) = ledger_files(a, &sid, tid, eid) {
                a.info(format!("ledger: {e}"));
            }
        }));
    }
    app.wake_runner();
    if let Some(w) = waited {
        return Ok(with(ok(Some(&board::get_task(app, t.id())?), None), w));
    }
    match buried {
        Some(q) => Ok(with(ok(Some(&t), None), json!({"block": crate::buried::reason(app, &q, &board::tb_cmd(app))}))),
        None => Ok(ok(Some(&t), None)),
    }
}

/// A working task's turn that ends saying it waits on other board tasks it never ran `tb wait-for` on
/// (`turn_wait`): the first time, the Stop is sent back with the exact line to run; when it ends again
/// still saying so, the board records the wait itself, as `tb wait-for` would. Either way it isn't left
/// on the owner. What the Stop answers with (`block`, `waited`), or None when the reply names no wait.
fn waits_in_reply(r: &mut Report, t: &Row, reply_end: &str) -> Result<Option<Value>> {
    let app = r.app;
    if r.spooled || t.s("status") != Some("working") || t.b("lost") || t.s("session_id") != r.sid() || crate::code_review::in_review(t) {
        return Ok(None);
    }
    let Some(w) = crate::turn_wait::waits_on(app, t, reply_end)? else { return Ok(None) };
    r.stalled = false;
    r.unshipped = None;
    let mine = crate::human::task_ref(t);
    if !as_bool(r.body.get("stop_hook_active"), false) {
        r.set_session_status("working")?;
        let them = crate::dispatch::say_refs(&[w.refs.clone(), w.refused.iter().map(|x| x.split(':').next().unwrap_or("").to_string()).collect()].concat());
        r.log(t.id(), "note", &format!("Its reply says it waits on {them} without recording it; sent back to record the wait"), None)?;
        return Ok(Some(json!({"block": crate::turn_wait::reason(app, &w, &mine)})));
    }
    if w.ids.is_empty() {
        return Ok(None);
    }
    r.log(t.id(), "note", &format!("Its reply still says it waits on {}, so the board recorded the wait", crate::dispatch::say_refs(&w.refs)), None)?;
    r.body["tasks"] = json!(w.refs.join(" "));
    r.body["why"] = json!(w.said);
    r.body["merged"] = json!(w.merged);
    let out = on_wait_for(r)?;
    let mut said = json!({"waited": t.id()});
    if out["moved_on"].as_bool() == Some(true) {
        // Its terminal has a line: it carries on with the next task in it, as after tb wait-for.
        said["block"] = out["context"].clone();
    }
    Ok(Some(said))
}

/// A working task's turn that ends saying it waits until a set time (a trigger wakes it at 06:30 UTC)
/// that it never ran `tb wait-until` on (`turn_wait::until`): the first time, the Stop is sent back with
/// the exact line to run; when it ends again still saying so, the board parks it itself. Either way it
/// isn't left on the owner. What the Stop answers with (`block`, `parked`), or None when it names no time.
fn parks_in_reply(r: &mut Report, t: &Row, reply_end: &str) -> Result<Option<Value>> {
    let app = r.app;
    if r.spooled || t.s("status") != Some("working") || t.b("lost") || t.s("session_id") != r.sid() || crate::code_review::in_review(t) {
        return Ok(None);
    }
    let Some(u) = crate::turn_wait::until(reply_end, now_ts()) else { return Ok(None) };
    r.stalled = false;
    r.unshipped = None;
    let when = crate::wait_until::say(&iso(u.at));
    if !as_bool(r.body.get("stop_hook_active"), false) {
        r.set_session_status("working")?;
        r.log(t.id(), "note", &format!("Its reply says it waits until {when} without parking; sent back to park it"), None)?;
        return Ok(Some(json!({"block": crate::turn_wait::until_reason(app, &u, &crate::human::task_ref(t))})));
    }
    park_from_reply(r, t, &u)?;
    Ok(Some(json!({"parked": t.id()})))
}

/// Parks working task `t` until the time its reply named, as `tb wait-until` would.
fn park_from_reply(r: &Report, t: &Row, u: &crate::turn_wait::Until) -> Result<()> {
    let when = crate::wait_until::say(&iso(u.at));
    r.log(t.id(), "note", &format!("Its reply says it waits until {when}, so the board parked it"), None)?;
    crate::wait_until::park(r.app, t, u.at, &u.plan, board::BOARD)?;
    Ok(())
}

/// The end of a turn on a terminal with no task (and not visiting a PR) that the board opened for
/// the owner's work or its own (`reply_screen::asks`): when its reply ends on a question, it's
/// screened like a task's turn.
fn screen_no_task_reply(r: &Report) -> Result<()> {
    let Some(sid) = r.sid.clone().filter(|_| !r.spooled) else { return Ok(()) };
    if prflow::visited_by(r.app, &sid)?.is_some() {
        return Ok(());
    }
    let Some(asks) = crate::reply_screen::asks(r.app, &sid)? else { return Ok(()) };
    let reply_end = { let end = r.b("last_message_end"); if end.trim().is_empty() { r.b("last_message") } else { end } };
    let Some(asked) = ends_on_question(&reply_end) else { return Ok(()) };
    let stopped_at = board::get_session(r.app, Some(&sid))?.and_then(|s| s.s("status_at").map(str::to_string)).unwrap_or_default();
    r.app.queue_ai(Box::new(move |a: &App| {
        if let Err(e) = crate::reply_screen::screen(a, &sid, asks, &asked, &stopped_at) {
            a.info(format!("reply question: {e}"));
        }
    }));
    Ok(())
}

static ASKS_OWNER: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\?(\s|$|[*_`)\x22'])|\b(tell me|let me know|answer the board question|your call|should i|do you want|would you like|want me to|which (one|option|way) do you)\b",
    )
    .unwrap()
});

/// The question a turn's reply ends on, when its last paragraph asks the owner something: a
/// sentence ending in "?", or asking for an answer in so many words ("tell me which…").
pub(crate) fn ends_on_question(reply: &str) -> Option<String> {
    let last = last_words(reply)?;
    asks_owner(last).then(|| one_line(last, 1000))
}

/// A reply's last paragraph with words in it: a closing horizontal rule (`---`, `***`) or other
/// paragraph with no letter or digit after it says nothing, so the paragraph above it ends the reply.
fn last_words(reply: &str) -> Option<&str> {
    reply.rsplit("\n\n").map(str::trim).find(|p| p.chars().any(char::is_alphanumeric))
}

/// `text` asks the owner something, by [`ends_on_question`]'s signals.
pub(crate) fn asks_owner(text: &str) -> bool {
    ASKS_OWNER.is_match(text)
}

/// Screens the question a turn's reply ended on, off the hook's clock: when the owner's rules answer
/// it, the answer goes to the agent; otherwise the task waits on the owner, who is alerted. It does
/// nothing when the terminal moved on meanwhile (another prompt, another task).
fn screen_reply(app: &App, tid: i64, sid: &str, name: &str, asked: &str) -> Result<()> {
    let t = board::get_task(app, tid)?;
    let screened = screen::reply_question(app, Some(&t), asked).unwrap_or(json!({}));
    if screened["verdict"] == "none" {
        return Ok(());
    }
    app.db.tx(|| {
        let t = board::get_task(app, tid)?;
        let idle = board::get_session(app, Some(sid))?.map(|s| s.s("status") == Some("idle")).unwrap_or(false);
        if t.s("status") != Some("working") || !idle || board::task_for_session(app, Some(sid))?.map(|s| s.id()) != Some(tid) {
            return Ok(());
        }
        if screened["verdict"] == "answered" {
            let src = screened["source"].as_str().unwrap_or("the rules");
            let ans = screened["answer"].as_str().unwrap_or("");
            board::log_event(app, tid, name, "question", &format!("Asked in its reply: {asked}"))?;
            board::log_event(app, tid, board::BOARD, "answer", &format!("Answered from {src} without asking you: {ans}"))?;
            let text = format!(
                "{} Answered from {src} without asking {}:\n{ans}\n\nCarry on with the work. If this answer really doesn't fit, ask again with {} question and say why.",
                handoff::marker(tid),
                app.cfg.owner,
                board::tb_cmd(app)
            );
            deliver::add(app, "answer", &text, tid, Some(sid), None)?;
            return Ok(());
        }
        let question = screened["question"].as_str().filter(|q| !q.trim().is_empty()).unwrap_or(asked);
        board::update_task(app, tid, fields!["status" => "needs", "needs_reason" => "question", "question" => question, "answered_at" => null, "lost" => 0])?;
        board::log_event(app, tid, name, "question", &format!("Asked in its reply: {question}"))?;
        app.db.x("UPDATE sessions SET status = 'needs' WHERE id = ? AND status != 'gone'", p![sid])?;
        crate::dispatch::add_free_alert(app, &format!("{}: {question}", rf("task", tid)), Some(tid), t.i("goal_id"))
    })
}

/// Files a turn's tools didn't make that turn up in a checkout anyway: the OS's and editors' own.
fn junk_file(path: &str) -> bool {
    let name = path.rsplit(crate::util::SEPARATORS).next().unwrap_or(path);
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini" | ".localized")
        || name.starts_with("._")
        || [".swp", ".swo", "~"].iter().any(|x| name.ends_with(x))
}

/// What changed in a checkout between two of the hook's tree stamps: the files whose content stamp is
/// new, different or gone (committed or reverted, still on disk), and the checkout's root with the
/// subject of a commit the reflog shows was made in between. HEAD moved by a pull, merge, rebase,
/// checkout or reset isn't a commit.
fn tree_changes(before: &Value, after: &Value) -> (Vec<String>, Option<(String, String)>) {
    let root = after["root"].as_str().unwrap_or("");
    if root.is_empty() || before["root"].as_str() != Some(root) {
        return (vec![], None);
    }
    let (was, now) = (&before["files"], &after["files"]);
    let mut files: Vec<String> =
        now.as_object().map(|n| n.iter().filter(|(f, stamp)| was.get(f.as_str()) != Some(*stamp)).map(|(f, _)| f.clone()).collect()).unwrap_or_default();
    if let Some(w) = was.as_object() {
        files.extend(w.keys().filter(|f| now.get(f.as_str()).is_none() && std::path::Path::new(f).exists()).cloned());
    }
    files.retain(|f| !junk_file(f));
    let commit = new_commit(before, after).map(|subject| (root.to_string(), subject));
    (files, commit)
}

const COMMIT_KINDS: &[&str] = &["commit", "cherry-pick", "revert"];

/// The subject of the newest commit made between two stamps, from the reflog entries the later one
/// has that the earlier one doesn't. A stamp with no reflog (an older hook) shows no commit.
fn new_commit(before: &Value, after: &Value) -> Option<String> {
    let (Some(was), Some(now)) = (before["reflog"].as_array(), after["reflog"].as_array()) else { return None };
    let fresh: &[Value] = match was.first() {
        Some(top) => match now.iter().position(|e| e == top) {
            Some(i) => &now[..i],
            None => {
                let since = top["at"].as_i64().unwrap_or(0);
                &now[..now.iter().take_while(|e| e["at"].as_i64().unwrap_or(0) > since).count()]
            }
        },
        None => now,
    };
    fresh.iter().find_map(|e| {
        let how = e["how"].as_str().unwrap_or("");
        let (kind, subject) = how.split_once(": ").unwrap_or((how, ""));
        COMMIT_KINDS.iter().any(|k| kind == *k || kind.starts_with(&format!("{k} ("))).then(|| subject.to_string())
    })
}

/// The directories a turn worked in: the terminal's folder, the folders of the files it edited and
/// the ones its shell commands moved into, named, or ran a file from. None when the terminal's folder
/// isn't known. A turn never leaves its checkout (`root`, the stamp's): a folder that holds the whole
/// checkout (`bash ../../../run.sh`) adds nothing. A file the shell sources (`source ~/.zshrc`) adds no
/// folder, even with HOME at the checkout's root.
fn turn_scope(cwd: &str, root: &str, turn: &transcript::Turn) -> Option<Vec<String>> {
    let mut dirs = turn_dirs(cwd, turn)?;
    let root = root.trim_end_matches(crate::util::SEPARATORS);
    if !root.is_empty() {
        let mut roots = vec![root.to_string()];
        roots.extend(crate::util::canonical(root).ok().map(|r| r.to_string_lossy().to_string()));
        let holds_root = |d: &str| d == "/" || roots.iter().any(|r| crate::util::is_under(r, d) && crate::util::path_key(r) != crate::util::path_key(d));
        dirs.retain(|d| !holds_root(d) && crate::util::canonical(d).map(|c| !holds_root(&c.to_string_lossy())).unwrap_or(true));
    }
    Some(dirs)
}

fn turn_dirs(cwd: &str, turn: &transcript::Turn) -> Option<Vec<String>> {
    let cwd = cwd.trim_end_matches(crate::util::SEPARATORS);
    if cwd.is_empty() {
        return None;
    }
    // From the terminal's folder, `~` the home folder.
    let full_path = |p: &str| {
        let p = crate::util::expand_home(p).to_string_lossy().into_owned();
        clean_path(&if absolute(&p) { p } else { crate::util::join_path(cwd, &p) })
    };
    let mut dirs = vec![clean_path(cwd)];
    for d in &turn.shell_dirs {
        dirs.push(full_path(d));
    }
    for p in &turn.shell_paths {
        // A path a command names: a folder or a file there already, itself; one not there yet (the
        // command makes it), the folder it goes in too. A folder's parent would widen the turn to the
        // whole checkout for one `ls ../`.
        let full = full_path(p);
        if !std::path::Path::new(&full).exists() {
            if let Some(parent) = std::path::Path::new(&full).parent() {
                dirs.push(parent.to_string_lossy().to_string());
            }
        }
        dirs.push(full);
    }
    for p in &turn.shell_runs {
        // A file a command runs or builds from (a script, a manifest, a config): what it writes can be
        // anywhere in its folder.
        let full = full_path(p);
        if let Some(parent) = std::path::Path::new(&full).parent() {
            dirs.push(parent.to_string_lossy().to_string());
        }
    }
    for f in &turn.files {
        if let Some(parent) = std::path::Path::new(f).parent().filter(|p| p.is_absolute()) {
            dirs.push(clean_path(&parent.to_string_lossy()));
        }
    }
    // Git names the checkout by its real path; the terminal may sit in it through a symlink.
    let real: Vec<String> = dirs.iter().filter_map(|d| crate::util::canonical(d).ok()).map(|d| d.to_string_lossy().to_string()).collect();
    dirs.extend(real);
    Some(dirs)
}

/// Whether `p` names a place without a folder to start from: `/…`, or on Windows `C:\…`, `C:/…`
/// and a Git Bash `/c/…`.
fn absolute(p: &str) -> bool {
    p.starts_with('/') || std::path::Path::new(p).is_absolute()
}

/// A path with `.` and `..` resolved by name, without touching the disk. On Windows with `\`, and a
/// Git Bash `/c/…` as `C:\…`.
fn clean_path(p: &str) -> String {
    if cfg!(windows) {
        return clean_windows_path(p);
    }
    let mut out: Vec<&str> = vec![];
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    format!("/{}", out.join("/"))
}

fn clean_windows_path(p: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let p = crate::util::from_git_bash(p);
    let mut out = PathBuf::new();
    for c in Path::new(&p).components() {
        match c {
            // Never above the drive.
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out.to_string_lossy().into_owned()
}

fn under_any(f: &str, dirs: &[String]) -> bool {
    dirs.iter().any(|d| d == "/" || crate::util::is_under(f, d))
}

const UNTRACKED_FILES_SHOWN: usize = 3;

/// The turn's edits that fall in a known project or the terminal's own folder.
fn project_files(app: &App, s: &Row, files: &[String]) -> Result<Vec<String>> {
    let here = s.s("project_path").filter(|p| !p.is_empty()).or(s.s("cwd")).unwrap_or("").trim_end_matches(crate::util::SEPARATORS).to_string();
    let mut roots: Vec<String> = crate::projects::list_projects(app)?
        .iter()
        .filter_map(|p| p["path"].as_str().map(|x| x.trim_end_matches(crate::util::SEPARATORS).to_string()))
        .filter(|p| !p.is_empty())
        .collect();
    if !here.is_empty() {
        roots.push(here.clone());
    }
    let mut out: Vec<String> = vec![];
    for f in files {
        let full = if absolute(f) { f.clone() } else { crate::util::join_path(&here, f) };
        let full = std::path::Path::new(&full).components().collect::<std::path::PathBuf>().to_string_lossy().to_string();
        if !out.contains(f) && !is_agent_memory(&full) && roots.iter().any(|root| crate::util::is_under(&full, root)) {
            out.push(f.clone());
        }
    }
    Ok(out)
}

/// A note in the agent's own memory (`~/.claude/projects/<project>/memory/…`): the agent's
/// bookkeeping, not work on the project, even when a project holds the home folder.
fn is_agent_memory(path: &str) -> bool {
    let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    !home.is_empty() && memory_under(path, &home)
}

fn memory_under(path: &str, home: &str) -> bool {
    let Some(rest) = crate::util::rel_under(path, home) else { return false };
    let Some(rest) = rest.strip_prefix(".claude/projects/") else { return false };
    let mut parts = rest.split('/');
    matches!((parts.next(), parts.next(), parts.next()), (Some(p), Some("memory"), Some(_)) if !p.is_empty())
}

fn shown_files(files: &[String]) -> String {
    let names: Vec<String> = files
        .iter()
        .take(UNTRACKED_FILES_SHOWN)
        .map(|f| std::path::Path::new(f).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| f.clone()))
        .collect();
    let more = files.len() - names.len();
    names.join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() }
}

/// A done task this terminal finished (no PR, not failed) that a follow-up turn changed code for.
fn reopens_on_change(t: &Row, sid: &str) -> bool {
    t.s("status") == Some("done") && !t.b("failed") && t.i("pr_num").is_none() && t.s("session_id").map(|s| s == sid).unwrap_or(true)
}

fn reopen(r: &Report, t: &Row, sid: &str) -> Result<()> {
    let app = r.app;
    let name = r.name();
    board::update_task(app, t.id(), fields!["session_id" => sid, "session_name" => name, "finished_at" => null, "lost" => 0])?;
    board::set_working(app, &board::get_task(app, t.id())?, &name, Some(&format!("Reopened: {} asked for more changes in {name}", app.cfg.owner)))?;
    board::update_task(app, t.id(), fields!["latest" => format!("Reopened for more changes in {name}.")])?;
    board::upsert_session(app, sid, fields!["last_task" => t.id()])?;
    Ok(())
}

/// A turn on a terminal with no task that changed code: what to tell the agent so the work gets
/// tracked. A follow-up on the done task this terminal last finished reopens it instead.
fn changed_with_no_task(r: &Report) -> Result<Option<String>> {
    let Some(sid) = r.sid.clone() else { return Ok(None) };
    if (r.turn_files.is_empty() && r.turn_commit.is_none()) || prflow::visited_by(r.app, &sid)?.is_some() {
        return Ok(None);
    }
    // The ticket desk works Jira, not code: its turns are never asked to track themselves.
    if crate::jira_desk::is_desk(r.app, Some(&sid))? || crate::review_triage::is_triage(r.app, Some(&sid))? {
        return Ok(None);
    }
    let Some(s) = board::get_session(r.app, Some(&sid))? else { return Ok(None) };
    let files = project_files(r.app, &s, &r.turn_files)?;
    let commit = match &r.turn_commit {
        Some((root, subject)) if !project_files(r.app, &s, std::slice::from_ref(root))?.is_empty() => Some(subject),
        _ => None,
    };
    if files.is_empty() && commit.is_none() {
        return Ok(None);
    }
    // A release cut this turn is board work already: its commit (version bump, changelog) isn't a task.
    if files.is_empty() && cut_release_this_turn(r, &s)? {
        return Ok(None);
    }
    let tb = board::tb_cmd(r.app);
    let shown = match commit {
        Some(subject) if files.is_empty() => format!("a commit: {subject}"),
        _ => shown_files(&files),
    };
    let last = board::find_task(r.app, s.i("last_task"))?;
    // tb wait-for this turn took the task off this terminal: the turn's edits came before it and are its work.
    if last.as_ref().is_some_and(|t| parked_this_turn(t, &sid, r.turn_at.as_deref())) {
        return Ok(None);
    }
    if let Some(last) = last {
        if last.s("status") == Some("done") && last.st("finished_at") >= r.turn_at.clone().unwrap_or_default() {
            return Ok(None);
        }
        if reopens_on_change(&last, &sid) {
            reopen(r, &last, &sid)?;
            return Ok(Some(format!(
                "[task-board] This turn changed code ({shown}) after {} was marked done, so the board reopened it. \
                 Finish it again now: {tb} submit \"<one paragraph covering all the work on it, old and new>\". \
                 Then end your turn without repeating your answer.",
                rf("task", last.id())
            )));
        }
    }
    let owner = &r.app.cfg.owner;
    let waiting = lines::summary(r.app, &sid)?;
    let switch = if waiting.is_empty() { String::new() } else { format!(" {waiting} If the work is one of those, run {tb} switch T<n> instead.") };
    let backlog = open_backlog(r.app, s.s("project"))?;
    let backlog = if backlog.is_empty() {
        String::new()
    } else {
        format!(" Open backlog items in this project: {backlog}. If one of them is this work, take it instead: {tb} task new --issue B<n> --here.")
    };
    Ok(Some(format!(
        "[task-board] This turn changed code ({shown}), but this terminal has no task, so the board isn't tracking the work. \
         Put it on the board now as a standalone task on this terminal: {tb} task new \"<short imperative title>\" \
         --detail \"<what {owner} asked for and what you changed>\" --est <len> --here (add --no-pr if it won't end in a PR). \
         If the work is a design (concepts, a canvas, mockups, a design artifact), make a goal for the feature first: \
         {tb} goal new \"<feature>\" --tldr \"…\" --outcome \"<done when>\" --est <len>, then the task with --kind design --goal G<n> --here; \
         the build tasks that follow go in that goal and wait for it.{backlog} \
         To check the board for this work first: {tb} search \"<words>\".{switch} Then end your turn without repeating your answer. \
         If {owner} said not to track it, just end your turn. The task-board skill's no-task.md has the rest."
    )))
}

/// Task `t` was parked by `tb wait-for` from terminal `sid` since the turn started (`turn_at`; any time when
/// the turn's start isn't known).
fn parked_this_turn(t: &Row, sid: &str, turn_at: Option<&str>) -> bool {
    waitsfor::parked(t).is_some_and(|p| p.s("session") == Some(sid) && turn_at.is_none_or(|at| p.st("at").as_str() >= at))
}

/// The terminal's project got a release since the turn started.
fn cut_release_this_turn(r: &Report, s: &Row) -> Result<bool> {
    let (Some(project), Some(at)) = (s.s("project").filter(|p| !p.is_empty()), r.turn_at.as_deref()) else { return Ok(false) };
    Ok(r.app.db.count("SELECT COUNT(*) FROM releases WHERE project = ? AND cut_at >= ?", p![project, at])? > 0)
}

const BACKLOG_SHOWN: usize = 5;

/// The project's open backlog items, newest first, as "B12 title; B9 title (and 3 more)"; a goal's items
/// count as its project's.
fn open_backlog(app: &App, project: Option<&str>) -> Result<String> {
    let Some(project) = project.filter(|p| !p.is_empty()) else { return Ok(String::new()) };
    let items = app.db.q(
        "SELECT i.id, i.title FROM issues i LEFT JOIN goals g ON g.id = i.goal_id \
         WHERE i.state = 'open' AND COALESCE(g.project, i.project) = ? ORDER BY i.created_at DESC, i.id DESC",
        p![project],
    )?;
    let mut shown = items
        .iter()
        .take(BACKLOG_SHOWN)
        .map(|b| format!("{} {}", rf("issue", b.id()), one_line(b.st("title").trim().trim_end_matches('.'), 80)))
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > BACKLOG_SHOWN {
        shown += &format!(" (and {} more)", items.len() - BACKLOG_SHOWN);
    }
    Ok(shown)
}

fn carry_on_text(app: &App, task: &str) -> String {
    let owner = &app.cfg.owner;
    format!(
        "[task-board] You ended your turn, but {task} isn't finished and nothing is waiting on {owner}: the board \
         started this turn and you didn't ask a question. Carry on with the next step now. If you really need {owner}, \
         run tb question; if you need another task's work, run tb wait-for, with --merged when you need its PR merged first."
    )
}

fn nudge(r: &Report) -> Result<Option<Value>> {
    let Some(t) = r.task()? else { return Ok(None) };
    r.app.db.x("UPDATE sessions SET board_prompt = 0 WHERE id = ?", p![r.sid()])?;
    deliver::add(r.app, "carry_on", &carry_on_text(r.app, &rf("task", t.id())), t.id(), None, None)?;
    deliver::take(r.app, r.sid(), &r.event)
}

/// The terminal on `t` stopped with nothing left running in it: whether the board sent the turn's prompt.
fn idle_on(r: &Report, t: &Row) -> Result<Option<bool>> {
    if t.s("status") != Some("working") || t.b("lost") || as_bool(r.body.get("stop_hook_active"), false) || crate::code_review::in_review(t) {
        return Ok(None);
    }
    let Some(s) = board::get_session(r.app, r.sid())? else { return Ok(None) };
    if t.s("session_id") != r.sid() || r.background.total() != 0 {
        return Ok(None);
    }
    Ok(Some(s.b("board_prompt")))
}

fn stalled(r: &Report, t: &Row) -> Result<bool> {
    Ok(idle_on(r, t)? == Some(true))
}

fn ship_text(app: &App, task: &str) -> String {
    let owner = &app.cfg.owner;
    format!(
        "[task-board] You ended your turn with {task}'s work committed on its branch but no PR. Don't leave it for \
         {owner} to ask: if the change is done, rebase onto the base, run the tests that cover it, push, and \
         tb submit \"<summary>\" --pr-body <file> (read pr.md); the board takes the PR to merge. If it isn't done, \
         carry on with it. If you're waiting on {owner} (they asked to look first, or you need their answer), say so \
         in one line and end your turn."
    )
}

/// Tells the owner's terminal once per commit to ship the work it left on its branch.
fn ship_nudge(r: &Report, head: &str) -> Result<Option<Value>> {
    let Some(t) = r.task()? else { return Ok(None) };
    let mut ctx = board::task_context(&t);
    ctx.insert("ship_nudged".into(), json!(head));
    board::save_context(r.app, t.id(), &ctx, false)?;
    deliver::add(r.app, "ship", &ship_text(r.app, &rf("task", t.id())), t.id(), None, None)?;
    deliver::take(r.app, r.sid(), &r.event)
}

/// The head of the task's branch when it has commits its base doesn't and no PR, read before the
/// transaction since it runs git.
fn unshipped(r: &Report, t: &Row) -> Option<String> {
    if has(t.s("pr_url")) || crate::code_review::in_review(t) || !projects::task_ships_pr(r.app, t).unwrap_or(false) {
        return None;
    }
    let base = steps::real_base(r.app, t).ok()?;
    let head = crate::propen::unshipped_head(&r.app.cfg.pr_body, r.cwd.as_deref()?, &base)?;
    (board::task_context(t).get("ship_nudged").and_then(|v| v.as_str()) != Some(head.as_str())).then_some(head)
}

fn on_pre_compact(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    if let Some(sid) = r.sid() {
        r.app.db.x("UPDATE sessions SET compacting_at = ?, compactions = COALESCE(compactions, 0) + 1 WHERE id = ?", p![r.at, sid])?;
    }
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let ctx = r.update_where(&t, false)?;
    r.log(t.id(), "checkpoint", "Saved before compacting", Some(json!({"context": ctx})))?;
    Ok(ok(Some(&t), None))
}

fn commit_subject(r: &Report, out: &str) -> String {
    COMMIT_RE
        .captures(out)
        .map(|c| c[1].trim().to_string())
        .or_else(|| r.git.s("commit").filter(|c| !c.is_empty()).map(|c| c.to_string()))
        .unwrap_or_else(|| "a commit".into())
}

/// Records the files a task's `git commit` changed for lesson picking (`relevance::add_commits`): the
/// commits its output names, else (a quiet commit) the checkout's head. A commit in another repository or another
/// task's worktree isn't the task's. Runs git, so it's called outside a transaction.
fn commit_paths(r: &Report, t: &Row) -> Result<()> {
    if r.event != "hook.commit" || !r.b("command").contains("git commit") || r.away(t)? {
        return Ok(());
    }
    let Some(dir) = r.place().filter(|d| std::path::Path::new(d).is_dir()) else { return Ok(()) };
    let out = r.b("output");
    let mut shas = crate::relevance::committed_shas(&out);
    // A quiet commit (`-q`) prints nothing; any other output with no commit line didn't commit.
    if shas.is_empty() && out.trim().is_empty() {
        let git = if r.commit_elsewhere().is_some() { &r.work_git } else { &r.git };
        shas.extend(git.s("sha").filter(|s| !s.is_empty()).map(str::to_string));
    }
    crate::relevance::add_commits(r.app, t.id(), &dir, &shas)
}

fn on_commit(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let cmd = r.b("command");
    let out = clip(&r.b("output"), 1000);
    r.update_where(&t, false)?;
    if r.away(&t)? {
        return Ok(ok(Some(&t), None));
    }
    if cmd.contains("git commit") {
        let subject = commit_subject(r, &out);
        r.log(t.id(), "commit", &format!("Committed: {}", one_line(&subject, 200)), None)?;
        let mut ctx = board::task_context(&board::get_task(app, t.id())?);
        let mut w = ctx.get("where").and_then(|v| v.as_object()).cloned().unwrap_or_default();
        w.insert("last_commit".into(), json!(subject));
        ctx.insert("where".into(), Value::Object(w));
        board::save_context(app, t.id(), &ctx, false)?;
    }
    r.mend_upstream(&t)?;
    if cmd.contains("git push") {
        let branch = r.git.s("branch").filter(|b| !b.is_empty()).unwrap_or("the branch").to_string();
        r.log(t.id(), "commit", &format!("Pushed {branch}"), None)?;
        let t = board::get_task(app, t.id())?;
        // Only a task that ends in a PR picks one up from a push; others may push a branch without shipping it.
        if let Some(pr) = find_pr(&out).filter(|_| crate::projects::task_ships_pr(app, &t).unwrap_or(false)) {
            prflow::link_pr(app, &t, &pr, &r.name())?;
        }
    }
    Ok(ok(Some(&t), None))
}

fn turn_windows(app: &App, sid: &str) -> Result<Option<Value>> {
    let s = board::get_session(app, Some(sid))?;
    Ok(s.and_then(|s| s.s("turn_windows").and_then(|t| serde_json::from_str::<Value>(t).ok())).filter(|w| w.is_object()))
}

/// Where a call's changed files go in the turn's windows: a subagent's count anywhere in the checkout
/// (`files`), a shell command's only in the folders the turn worked in (`shell_files`), as an older
/// hook's turn did, so a save in a sibling folder during a long command isn't the agent's.
fn window_key(tool: &str) -> &'static str {
    if tool == "Agent" || tool == "Task" { "files" } else { "shell_files" }
}

/// The calls the hook opens a window for.
const WINDOW_TOOLS: &[&str] = &["Bash", "PowerShell", "Agent", "Task"];

/// Adds what changed in the checkout between a call's two stamps to the turn's windows, under `key`.
fn window_changes(windows: &mut Value, key: &str, before: &Value, after: &Value) {
    let (files, commit) = tree_changes(before, after);
    if !windows[key].is_array() {
        windows[key] = json!([]);
    }
    let list = windows[key].as_array_mut().expect("an array");
    for f in files {
        if !list.iter().any(|x| x.as_str() == Some(f.as_str())) {
            list.push(json!(f));
        }
    }
    if let Some((root, subject)) = commit {
        windows["commit"] = json!([root, subject]);
    }
}

/// What the turn's windows still open at the Stop, and its calls that have none, add to the turn.
///
/// Each window is one call, paired with that call in the transcript among the calls since the prompt
/// the hooks last saw (`Turn::current_calls`): by its `tool_use_id`; an id the hook made up (the call's
/// tool and input) with that key's calls, the n-th window started with the n-th call; and a made-up id
/// the transcript shows no call for (a hook rewrote the input) with the unpaired calls of its tool, when
/// there are as many of each. A paired call ran unless the transcript shows no result or a refusal for
/// it; an unpaired made-up window can't be told apart, so it ran, unless it started while a subagent's
/// window was open: then it's the subagent's own call, which that window covers. An open window that ran counts to the
/// Stop's stamp. A call with no window that ran (its start lost on the way, as under load) counts from
/// the prompt's stamp, once more of them ran than unpaired windows of their tool could stand for.
fn settle_windows(windows: &mut Value, turn: Option<&transcript::Turn>, before: Option<&Value>, after: &Value) {
    struct Window {
        id: String,
        entry: Value,
        call: Option<usize>,
    }
    let mut list: Vec<Window> = windows["calls"]
        .as_object()
        .map(|o| o.iter().flat_map(|(id, l)| l.as_array().into_iter().flatten().map(|e| Window { id: id.clone(), entry: e.clone(), call: None })).collect())
        .unwrap_or_default();
    list.sort_by_key(|w| w.entry["order"].as_u64().unwrap_or(0));
    let made_up = |id: &str| id.starts_with("call-");
    let none = transcript::Turn::default();
    let calls = turn.unwrap_or(&none).current_calls();
    let mut paired = vec![false; calls.len()];
    for w in list.iter_mut().filter(|w| !made_up(&w.id)) {
        w.call = calls.iter().position(|(id, _, _)| *id == w.id);
        if let Some(i) = w.call {
            paired[i] = true;
        }
    }
    let mut by_key: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for (i, (_, key, _)) in calls.iter().enumerate().filter(|(i, _)| !paired[*i]) {
        by_key.entry(key.as_str()).or_default().push(i);
    }
    let mut nth: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut orphans: Vec<usize> = vec![];
    for (j, w) in list.iter_mut().enumerate().filter(|(_, w)| made_up(&w.id)) {
        let n = nth.entry(w.id.clone()).or_default();
        match by_key.get(w.id.as_str()) {
            Some(same) => w.call = same.get(*n).copied(),
            None if w.entry["inside"] == true => {}
            None => orphans.push(j),
        }
        *n += 1;
        if let Some(i) = w.call {
            paired[i] = true;
        }
    }
    let mut unpaired: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for tool in WINDOW_TOOLS {
        let mine: Vec<usize> = orphans.iter().copied().filter(|&j| list[j].entry["tool"].as_str() == Some(*tool)).collect();
        let free: Vec<usize> = (0..calls.len()).filter(|&i| !paired[i] && calls[i].2 == *tool).collect();
        if !mine.is_empty() && mine.len() == free.len() {
            for (&j, &i) in mine.iter().zip(&free) {
                list[j].call = Some(i);
                paired[i] = true;
            }
        } else {
            unpaired.insert(tool.to_string(), mine.len());
        }
    }
    for w in list.iter().filter(|w| w.entry["closed"] != true) {
        let ran = match (turn, w.call) {
            (None, _) => true,
            (Some(turn), Some(i)) => turn.ran(&calls[i].0) == Some(true),
            (Some(turn), None) if !made_up(&w.id) => turn.ran(&w.id) == Some(true),
            // One the transcript doesn't show, started inside a subagent's window: the subagent's own
            // call, which its window covers.
            (Some(_), None) if w.entry["inside"] == true => false,
            (Some(_), None) => true,
        };
        if ran {
            window_changes(windows, window_key(w.entry["tool"].as_str().unwrap_or("")), &w.entry["tree"], after);
        }
    }
    let (Some(turn), Some(before)) = (turn, before) else { return };
    for tool in WINDOW_TOOLS {
        let lost = (0..calls.len()).filter(|&i| !paired[i] && calls[i].2 == *tool && turn.ran(&calls[i].0) == Some(true)).count();
        if lost > unpaired.get(*tool).copied().unwrap_or(0) {
            window_changes(windows, window_key(tool), before, after);
        }
    }
}

/// `hook.tool_start`: a Bash or subagent call is starting; its stamp opens its window.
fn on_tool_start(r: &mut Report) -> Result<Value> {
    let Some(sid) = r.sid().filter(|_| !r.spooled) else { return Ok(ok(None, None)) };
    let app = r.app;
    let mut windows = turn_windows(app, sid)?.unwrap_or_else(|| json!({"calls": {}, "files": [], "commit": null}));
    if !windows["calls"].is_object() {
        windows["calls"] = json!({});
    }
    let mut tree = r.body.get("tree").cloned().filter(|t| t.is_object()).unwrap_or(Value::Null);
    if tree.is_null() {
        // No stamp (git ran past the hook's limit, as under load): the window opens at the prompt's.
        tree = board::get_session(app, Some(sid))?.and_then(|s| s.s("turn_tree").and_then(|t| serde_json::from_str::<Value>(t).ok())).unwrap_or(Value::Null);
    }
    let id = r.b("tool_use_id");
    let background = as_bool(r.body.get("background"), false);
    // One window per call, in the order they started: the same id again (one the hook made from the
    // call's tool and input) is another call, with its own stamp.
    let order = windows["count"].as_u64().unwrap_or(0);
    windows["count"] = json!(order + 1);
    // Started while a subagent's window was open: maybe one of the subagent's own calls.
    let inside = windows["calls"].as_object().is_some_and(|o| o.values().flat_map(|l| l.as_array().into_iter().flatten()).any(|w| window_key(w["tool"].as_str().unwrap_or("")) == "files" && w["closed"] != true));
    if !windows["calls"][&id].is_array() {
        windows["calls"][&id] = json!([]);
    }
    if let Some(list) = windows["calls"][&id].as_array_mut() {
        list.push(json!({"tree": tree, "tool": r.b("tool"), "background": background, "order": order, "closed": false, "inside": inside}));
    }
    if as_bool(r.body.get("ends"), false) {
        // Opened by hooks that send ToolEnd: the Stop can go by the windows before the first one ends.
        windows["ends"] = json!(true);
    }
    app.db.x("UPDATE sessions SET turn_windows = ? WHERE id = ?", p![jdumps(&windows), sid])?;
    Ok(ok(None, None))
}

/// `hook.tool_end`: the call finished; what changed while it ran is the turn's. A call run in the
/// background goes on past its end, so its window stays open to the Stop.
fn on_tool_end(r: &mut Report) -> Result<Value> {
    let Some(sid) = r.sid().filter(|_| !r.spooled) else { return Ok(ok(None, None)) };
    let app = r.app;
    // These hooks close the windows they open, so the Stop can go by them.
    app.db.x("UPDATE sessions SET tool_ends = 1 WHERE id = ? AND COALESCE(tool_ends, 0) = 0", p![sid])?;
    let Some(mut windows) = turn_windows(app, sid)? else { return Ok(ok(None, None)) };
    let id = r.b("tool_use_id");
    // The newest of this id's calls still open: a twin left open before it was refused (no end comes
    // for one), so the end is the later call's.
    let Some(i) = windows["calls"][&id].as_array().and_then(|l| l.iter().rposition(|w| w["closed"] != true && w["background"] != true)) else {
        return Ok(ok(None, None));
    };
    let Some(after) = r.body.get("tree").filter(|t| t.is_object()) else {
        // No stamp (git ran past the hook's limit): the window stays open, to the Stop's.
        return Ok(ok(None, None));
    };
    let open = windows["calls"][&id][i].clone();
    window_changes(&mut windows, window_key(open["tool"].as_str().unwrap_or("")), &open["tree"], after);
    windows["calls"][&id][i]["closed"] = json!(true);
    app.db.x("UPDATE sessions SET turn_windows = ? WHERE id = ?", p![jdumps(&windows), sid])?;
    Ok(ok(None, None))
}

fn on_session_end(r: &mut Report) -> Result<Value> {
    let reason = { let x = r.b("reason"); if x.is_empty() { "other".to_string() } else { x } };
    let t = r.task()?;
    if reason == "clear" {
        r.touch_session(true)?;
        return Ok(ok(t.as_ref(), None));
    }
    r.touch_session(false)?;
    if let Some(sid) = r.sid.clone() {
        board::session_gone_with(r.app, &sid, &reason, r.exit_detail.as_deref())?;
    }
    Ok(ok(t.as_ref(), None))
}

fn pr_visit_paused(r: &Report, message: &str) -> Result<Value> {
    let t = prflow::visited_by(r.app, r.sid().unwrap_or(""))?;
    let reply_end = { let end = r.b("last_message_end"); if end.trim().is_empty() { r.b("last_message") } else { end } };
    let asked = ends_on_question(&reply_end).filter(|_| !r.spooled);
    if let (Some(t), Some(asked), Some(sid)) = (&t, asked, r.sid.clone()) {
        // The visit ended by asking the owner something in its reply: screen it like a task's turn.
        let (tid, name, message) = (t.id(), r.name(), message.to_string());
        r.app.queue_ai(Box::new(move |a: &App| {
            if let Err(e) = screen_visit_reply(a, tid, &sid, &name, &asked, &message) {
                a.info(format!("visit reply question: {e}"));
            }
        }));
        return Ok(ok(Some(t), None));
    }
    if let Some(t) = &t {
        if prflow::stopped(r.app, t, &r.name(), message, false, None)? {
            r.set_session_status("needs")?;
        }
    }
    Ok(ok(t.as_ref(), None))
}

/// Screens the question a PR visit's reply ended on, off the hook's clock: when the owner's rules answer
/// it, the answer goes to the visiting agent; otherwise it's put to the owner on the PR, as a `tb question`
/// from the visit is. A reply that asks nothing after all is a plain stop. It does nothing when the
/// terminal moved on meanwhile.
fn screen_visit_reply(app: &App, tid: i64, sid: &str, name: &str, asked: &str, message: &str) -> Result<()> {
    let t = board::get_task(app, tid)?;
    let screened = screen::reply_question(app, Some(&t), asked).unwrap_or(json!({}));
    app.db.tx(|| {
        let idle = board::get_session(app, Some(sid))?.map(|s| s.s("status") == Some("idle")).unwrap_or(false);
        let Some(t) = prflow::visited_by(app, sid)?.filter(|v| v.id() == tid && idle) else { return Ok(()) };
        match screened["verdict"].as_str() {
            Some("none") => {
                if prflow::stopped(app, &t, name, message, false, None)? {
                    app.db.x("UPDATE sessions SET status = 'needs' WHERE id = ? AND status != 'gone'", p![sid])?;
                }
            }
            Some("answered") => {
                let src = screened["source"].as_str().unwrap_or("the rules");
                let ans = screened["answer"].as_str().unwrap_or("");
                board::log_event(app, tid, name, "question", &format!("Asked in its reply on PR #{}: {asked}", t.i0("pr_num")))?;
                board::log_event(app, tid, board::BOARD, "answer", &format!("Answered from {src} without asking you: {ans}"))?;
                let text = format!(
                    "{} Answered from {src} without asking {}:\n{ans}\n\nCarry on with the PR. If this answer really doesn't fit, ask again with {} question and say why.",
                    handoff::marker(tid),
                    app.cfg.owner,
                    board::tb_cmd(app)
                );
                deliver::add(app, "answer", &text, tid, Some(sid), None)?;
            }
            _ => {
                let question = screened["question"].as_str().filter(|q| !q.trim().is_empty()).unwrap_or(asked);
                let wrote = (question != asked).then_some(asked);
                raise_question(app, &t, true, name, question, wrote, None, None)?;
                app.db.x("UPDATE sessions SET status = 'needs' WHERE id = ? AND status != 'gone'", p![sid])?;
            }
        }
        Ok(())
    })
}

/// Events that show the terminal's Claude is trying the API again, which ends "offline"; and the ones
/// that show a turn got through (or it started over), which also end the run of failed tries.
const API_RETRY_EVENTS: &[&str] = &["hook.session_start", "hook.prompt", "hook.stop"];
const API_BACK_EVENTS: &[&str] = &["hook.session_start", "hook.stop"];

/// A turn that ended on an API error: `("network", ..)` when the connection went, `("limit", ..)` on a
/// usage limit Claude Code waits out (not a plain 429), else `("api", ..)`, with the sentence the board
/// shows for it.
fn api_error_of(r: &Report) -> (&'static str, String) {
    let error = r.b("error");
    let detail = one_line(&{ let d = r.b("error_details"); if d.is_empty() { r.b("last_message") } else { d } }, 300);
    let (kind, what) = if NETWORK_RE.is_match(&format!("{error} {detail}")) {
        ("network", "Lost its network connection")
    } else if LIMIT_RE.is_match(&detail) || (error == "rate_limit" && LIMIT_RE.is_match(&r.b("last_message"))) {
        ("limit", "Hit a usage limit")
    } else {
        ("api", match error.as_str() {
            "rate_limit" => "Hit a rate limit",
            "overloaded" => "The Claude API is overloaded",
            "authentication_failed" | "oauth_org_not_allowed" | "cloud_credential_error" => "Claude Code isn't logged in",
            "billing_error" | "account_on_hold" | "verification_required" => "The Claude account needs attention",
            "server_error" => "The Claude API failed",
            _ => "The Claude API returned an error",
        })
    };
    (kind, if detail.is_empty() { what.to_string() } else { format!("{what} ({detail})") })
}

/// A turn that died on an API error. A lost connection is Midna's to fix: it sends `continue` once
/// the network is back (`agents.resume_after_network`), so the task stays Working until Midna is off
/// or has given up. Claude Code waits out a usage limit and carries on by itself at the reset, so the
/// board leaves that terminal open (`board::limited`). Any other error needs the owner.
fn on_api_error(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let (kind, text) = api_error_of(r);
    let network = kind == "network";
    let prev = board::get_session(app, r.sid())?;
    let streak = prev.as_ref().filter(|s| network && s.i0("api_error_tries") > 0);
    let tries = streak.map(|s| s.i0("api_error_tries")).unwrap_or(0) + network as i64;
    let since = streak.and_then(|s| s.s("api_error_at").map(str::to_string)).unwrap_or_else(now_iso);
    app.db.x(
        "UPDATE sessions SET api_error = ?, api_error_kind = ?, api_error_at = ?, api_error_tries = ? WHERE id = ?",
        p![text, kind, since, tries, r.sid()],
    )?;
    r.set_session_status("idle")?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    if t.s("status") != Some("working") || t.b("lost") || t.s("session_id") != r.sid() {
        return Ok(ok(Some(&t), None));
    }
    if network && midna::resumes_after_network(app) && tries <= midna::RESUME_TRIES {
        let note = format!("{text}. Midna will tell it to carry on once the network is back");
        board::update_task(app, t.id(), fields!["latest" => one_line(&note, 200)])?;
        r.log(t.id(), "status", &note, None)?;
        return Ok(ok(Some(&t), None));
    }
    let ask = if network && tries > midna::RESUME_TRIES {
        format!("{text}. Midna told it to carry on {} and it still couldn't connect; type anything in the terminal to try again", plural(midna::RESUME_TRIES, "time"))
    } else if kind == "limit" {
        format!("{text}. Claude Code carries on by itself once it resets")
    } else {
        format!("{text}. Its turn stopped; type anything in the terminal to carry on")
    };
    board::update_task(app, t.id(), fields!["status" => "needs", "needs_reason" => if network { "offline" } else { "api_error" }, "question" => ask, "answered_at" => null])?;
    r.log(t.id(), "question", &ask, None)?;
    Ok(ok(Some(&t), None))
}

fn on_attention(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let kind = r.b("notification_type");
    if kind == "idle_prompt" {
        // Every idle prompt recounts, so work that finished since the last Stop stops holding it.
        r.note_background(r.background)?;
        if r.background.total() > 0 {
            r.waiting_on_background = true;
            return Ok(ok(r.task()?.as_ref(), None));
        }
    }
    if kind == "idle_prompt" {
        // Parked until a set time (`tb wait-until`): idle at its prompt is what it's meant to be.
        if let Some(t) = r.task()?.filter(|t| crate::wait_until::waiting(t) && t.s("session_id") == r.sid()) {
            return Ok(ok(Some(&t), None));
        }
    }
    r.set_session_status("needs")?;
    let Some(t) = r.task()? else {
        let m = one_line(&{ let m = r.b("message"); if m.is_empty() { r.b("title") } else { m } }, 500);
        return pr_visit_paused(r, &m);
    };
    if t.s("status") == Some("done") {
        return Ok(ok(Some(&t), None));
    }
    if !(t.s("status") == Some("working") || (t.s("status") == Some("needs") && t.s("needs_reason") == Some("attention"))) {
        return Ok(ok(Some(&t), None));
    }
    // Its picker is up: the picker says more than the notification about it.
    if crate::ask::is_picker(&t) {
        return Ok(ok(Some(&t), None));
    }
    let default = if kind == "idle_prompt" { "Waiting for your input in the terminal" } else { "Waiting for you in the terminal" };
    let raw = { let m = r.b("message"); if m.is_empty() { r.b("title") } else { m } };
    // Claude's idle notification only says it's waiting; the end of its last reply says on what.
    let said = if kind == "idle_prompt" { transcript::last_reply_at(&app.cfg.claude_projects, Some(&r.b("transcript_path"))) } else { None };
    if let Some(reply) = said.as_deref().filter(|_| t.s("status") == Some("working") && t.s("session_id") == r.sid()) {
        // Its reply says it waits on other tasks (its Stop never got to say so): that's a wait, not the owner.
        if let Some(w) = crate::turn_wait::waits_on(app, &t, reply)?.filter(|w| !w.ids.is_empty()) {
            r.log(t.id(), "note", &format!("Its reply says it waits on {}, so the board recorded the wait", crate::dispatch::say_refs(&w.refs)), None)?;
            r.body["tasks"] = json!(w.refs.join(" "));
            r.body["why"] = json!(w.said);
            r.body["merged"] = json!(w.merged);
            let out = on_wait_for(r)?;
            if let (Some(text), Some(next)) = (out["context"].as_str().filter(|_| out["moved_on"] == true), board::task_for_session(app, r.sid())?) {
                // The turn is over, so the next task in the terminal's line goes to it as a delivery.
                deliver::add(app, "line_next", text, next.id(), None, None)?;
            }
            return Ok(with(ok(Some(&t), None), json!({"waited": t.id(), "parked": out["parked"]})));
        }
        // Its reply says it waits until a set time (its Stop never got to say so): park it, idle on purpose.
        if let Some(u) = crate::turn_wait::until(reply, now_ts()) {
            park_from_reply(r, &t, &u)?;
            r.set_session_status("idle")?;
            return Ok(with(ok(Some(&board::get_task(app, t.id())?), None), json!({"parked": t.id()})));
        }
    }
    let message = match said.as_deref().and_then(last_paragraph) {
        Some(p) => one_line(&p, 500),
        None => one_line(if raw.is_empty() { default } else { &raw }, 500),
    };
    if t.s("status") == Some("needs") && t.s("question") == Some(message.as_str()) {
        return Ok(ok(Some(&t), None));
    }
    board::update_task(app, t.id(), fields!["status" => "needs", "needs_reason" => "attention", "question" => message, "answered_at" => null])?;
    r.log(t.id(), "question", &format!("Waiting for you: {message}"), None)?;
    Ok(ok(Some(&t), None))
}

/// The last paragraph of a reply, where it says what it waits for.
fn last_paragraph(reply: &str) -> Option<String> {
    last_words(reply).map(str::to_string)
}

/// Claude showed its question picker (`AskUserQuestion`): the task waits on the owner, who answers it
/// in the terminal, and the app shows its questions and options.
fn on_ask(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some((line, ask)) = crate::ask::from_picker(r.body.get("tool_input").unwrap_or(&Value::Null)) else {
        return Ok(ok(r.task()?.as_ref(), None));
    };
    r.set_session_status("needs")?;
    let Some(t) = r.task()? else { return pr_visit_paused(r, &line) };
    if t.s("status") != Some("working") && !(t.s("status") == Some("needs") && t.s("needs_reason") == Some("attention")) {
        return Ok(ok(Some(&t), None));
    }
    board::update_task(app, t.id(), fields!["status" => "needs", "needs_reason" => "attention", "question" => line, "ask" => ask, "answered_at" => null])?;
    r.log(t.id(), "question", &format!("Asked you in its terminal: {line}"), None)?;
    Ok(ok(Some(&t), None))
}

/// The picker closed (answered, or turned down): the task is back at work.
fn on_ask_done(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    if !crate::ask::is_picker(&t) {
        return Ok(ok(Some(&t), None));
    }
    r.set_session_status("working")?;
    board::update_task(app, t.id(), fields!["status" => "working", "needs_reason" => null, "question" => null, "answered_at" => now_iso()])?;
    Ok(ok(Some(&t), None))
}

fn on_note(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let text = one_line(&r.b("text"), 2000);
    if text.is_empty() {
        return err(400, "A note needs some text.");
    }
    let t = r.task()?;
    let kind = { let k = r.b("note_kind"); if k.is_empty() { let k2 = r.b("kind"); if k2.is_empty() { "finding".to_string() } else { k2 } } else { k } };
    let goal = r.body.get("goal").cloned().unwrap_or(Value::Null);
    let goal_id = match &goal {
        Value::String(s) if Regex::new(r"^\s*[Gg]?\d+\s*$").unwrap().is_match(s) => parse_ref_str(s.trim(), "goal")?,
        Value::Number(n) => n.as_i64(),
        v if as_bool(Some(v), false) => t.as_ref().and_then(|t| t.i("goal_id")),
        _ => None,
    };
    if let Some(gid) = goal_id {
        board::get_goal(app, gid)?;
        let source = t.as_ref().map(|t| rf("task", t.id())).unwrap_or_else(|| r.name());
        board::add_goal_note(app, gid, &kind, &text, Some(&source), false, t.as_ref().map(|t| t.id()))?;
        if let Some(t) = &t {
            r.log(t.id(), "note", &format!("Goal note ({kind}): {text}"), None)?;
        }
        return Ok(with(ok(t.as_ref(), None), json!({"goal": rf("goal", gid)})));
    }
    let Some(t) = t else { return Ok(ok(None, None)) };
    r.log(t.id(), "note", &text, None)?;
    board::update_task(app, t.id(), fields!["latest" => one_line(&text, 200)])?;
    Ok(ok(Some(&t), None))
}

/// `tb estimate <len>`: the task's estimate of its working time, for one made without one.
fn on_estimate(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return err(400, "This terminal has no task: name it with --task T<n>.") };
    let Some(min) = estimate::parse(r.body.get("est"))? else {
        return err(400, format!("Give the estimate as a length: tb estimate 45m (or 3h, 1h30m), {}", estimate::what_it_is(r.app)));
    };
    estimate::set_task(r.app, &t, min, &r.name())?;
    Ok(with(ok(Some(&t), None), json!({"est_min": min, "est": estimate::len(min as f64)})))
}

fn on_checkpoint(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let mut ctx = r.update_where(&t, false)?;
    for key in ["done", "next", "decisions", "files", "answers"] {
        if let Some(v) = r.body.get(key).filter(|v| !v.is_null()) {
            ctx.insert(key.into(), json!(str_list(Some(v))));
        }
    }
    let n = ctx.i("checkpoints").unwrap_or(0) + 1;
    ctx.insert("checkpoints".into(), json!(n));
    ctx.insert("saved_at".into(), json!(now_iso()));
    board::save_context(app, t.id(), &ctx, false)?;
    let list = |k: &str| str_list(ctx.get(k));
    let (done, next, dec) = (list("done"), list("next"), list("decisions"));
    r.log(
        t.id(),
        "checkpoint",
        &format!("Checkpoint: {}", done.last().cloned().unwrap_or_else(|| "progress saved".into())),
        Some(json!({"done": done, "next": next, "decisions": dec})),
    )?;
    let mut latest = vec![];
    if let Some(d) = done.last() {
        latest.push(format!("{}.", d.trim_end_matches('.')));
    }
    if let Some(n) = next.first() {
        latest.push(format!("Next: {}.", n.trim_end_matches('.')));
    }
    if !latest.is_empty() && t.s("status") != Some("needs") {
        board::update_task(app, t.id(), fields!["latest" => one_line(&latest.join(" "), 240)])?;
    }
    Ok(ok(Some(&t), None))
}

fn snapshot(r: &Report, t: Option<&Row>, output: &str) -> Result<Value> {
    let mut snap = Row::new();
    let w = t.map(|t| board::task_context(t).get("where").and_then(|v| v.as_object()).cloned().unwrap_or_default()).unwrap_or_default();
    if let Some(t) = t {
        let ctx = board::task_context(t);
        snap.insert(
            "task".into(),
            json!(format!("{} · {}{}", rf("task", t.id()), t.st("title"), if t.i("goal_id").is_some() { "" } else { " (no goal)" })),
        );
        let step = str_list(ctx.get("next")).first().cloned().or_else(|| t.s("latest").map(|s| s.to_string()));
        if let Some(s) = step.filter(|s| !s.is_empty()) {
            snap.insert("step".into(), json!(one_line(&s, 300)));
        }
    }
    snap.insert("terminal".into(), json!(r.name()));
    if let Some(b) = r.git.s("branch").or(w.s("branch")).filter(|s| !s.is_empty()) {
        snap.insert("branch".into(), json!(b));
    }
    if let Some(c) = r.git.s("commit").or(w.s("last_commit")).filter(|s| !s.is_empty()) {
        snap.insert("last_commit".into(), json!(c));
    }
    if let Some(u) = r.git.i("uncommitted").or(w.i("uncommitted")) {
        snap.insert("uncommitted".into(), json!(u));
    }
    if let Some(t) = t {
        if let Some(last) = r.app.db.q1("SELECT text FROM events WHERE task_id = ? AND kind = 'turn' ORDER BY at DESC, id DESC LIMIT 1", p![t.id()])? {
            snap.insert("last_turn".into(), last.v("text"));
        }
    }
    if !output.trim().is_empty() {
        snap.insert("output".into(), json!(clip(output.trim(), 1500)));
    }
    Ok(Value::Object(snap))
}

fn on_found(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let title = one_line(&{ let t = r.b("title"); if t.is_empty() { r.b("text") } else { t } }, 300);
    if title.is_empty() {
        return err(400, "A found report needs a title.");
    }
    let kind = { let k = r.b("kind"); if ISSUE_KINDS.contains(&k.as_str()) { k } else { "bug".into() } };
    let detail = r.b("detail");
    let t = match r.task()? {
        Some(t) => Some(t),
        None => blocks::session_task(app, r.sid())?,
    };
    let snap = snapshot(r, t.as_ref(), &r.b("output"))?;
    let s = board::get_session(app, r.sid())?;
    let mut goal_id = t.as_ref().and_then(|t| t.i("goal_id"));
    let mut project = t
        .as_ref()
        .and_then(|t| t.s("project").map(|s| s.to_string()))
        .or_else(|| s.as_ref().and_then(|s| s.s("project").map(|x| x.to_string())))
        .or_else(|| r.cwd.as_deref().and_then(base_name));
    if body_has(&r.body, "goal") {
        let g = board::get_goal(app, need_ref(&r.body["goal"], "goal")?)?;
        goal_id = Some(g.id());
        project = g.s("project").map(|s| s.to_string());
    } else if body_has(&r.body, "project") {
        goal_id = None;
        project = Some(r.b("project"));
    }
    let filer = blocks::Filer { task: t.as_ref(), goal_id, always: false };
    let marked = blocks::read(&r.body, &filer, None, &title)?;
    let misses = marked.level == blocks::GOAL;
    // A miss that needs the owner's call stays on Needs you; any other goes to an agent (`misses.rs`).
    let owner_call = as_bool(r.body.get("needs_owner"), false);
    if owner_call && !misses {
        return err(400, "--needs-owner is for a miss on the goal's done-when: give it with --misses-goal.");
    }
    let key = norm_title(&title);
    let cands = match goal_id {
        Some(g) => app.db.q("SELECT * FROM issues WHERE state = 'open' AND goal_id = ?", p![g])?,
        None => app.db.q("SELECT * FROM issues WHERE state = 'open' AND goal_id IS NULL AND project IS ?", p![project])?,
    };
    let name = r.name();
    let while_on = t.as_ref().map(|t| format!(" while working on {}", rf("task", t.id()))).unwrap_or_default();
    if let Some(dup) = cands.iter().find(|c| norm_title(&c.st("title")) == key) {
        let mut text = format!("Seen again by {name}{while_on}. Merged here with its own snapshot instead of adding a second issue.");
        if !detail.is_empty() {
            text += &format!(" They said: “{}”", one_line(&detail, 400));
        }
        board::add_issue_event(app, dup.id(), &name, "seen", &text, Some(&snap))?;
        if owner_call {
            crate::misses::mark_owner(app, dup.id())?;
        }
        let took = blocks::mark(app, dup.id(), &marked, goal_id, &dup.st("title"), &name, false, t.as_ref())?;
        if let Some(t) = &t {
            let took = took.as_deref().map(|w| format!(" {w}")).unwrap_or_default();
            r.log(
                t.id(),
                "found",
                &format!("Found an issue: {title}. It was already in the backlog as {}, so this sighting was added to it.{took}", rf("issue", dup.id())),
                Some(json!({"issue": dup.id()})),
            )?;
        }
        return Ok(with(ok(t.as_ref(), None), json!({"issue": rf("issue", dup.id()), "seen": true, "misses_goal": misses, "blocks": marked.level, "held": took})));
    }
    let now = now_iso();
    let how = match &t {
        Some(t) => format!("The {name} terminal reported it while working on {}.", rf("task", t.id())),
        None => format!("The {name} terminal reported it while not on a task."),
    };
    let said = format!("“{}”", one_line(if detail.is_empty() { &title } else { &detail }, 1000));
    let iid = app.db.insert(
        "issues",
        fields!["goal_id" => goal_id, "project" => project, "kind" => kind, "title" => title,
                "detail" => if detail.is_empty() { None } else { Some(detail.clone()) }, "said" => said, "how" => how,
                "source" => "terminal", "found_by_task" => t.as_ref().map(|t| t.id()), "found_by_session" => r.sid(),
                "found_by_name" => name, "state" => "open", "snapshot" => jdumps(&snap), "created_at" => now, "updated_at" => now,
                "needs_owner" => owner_call as i64]
            .into_iter()
            .chain(blocks::fields(&marked))
            .collect(),
    )?;
    board::add_issue_event(app, iid, &name, "report", &format!("Reported{while_on}"), Some(&snap))?;
    let took = blocks::mark(app, iid, &marked, goal_id, &title, &name, true, t.as_ref())?;
    if let Some(g) = goal_id {
        app.db.x(
            "UPDATE tasks SET ctx_version = COALESCE(ctx_version, 1) + 1 WHERE goal_id = ? AND status != 'done' AND id IS NOT ?",
            p![g, t.as_ref().map(|t| t.id())],
        )?;
    }
    if let Some(t) = &t {
        let text = if misses && took.is_some() {
            format!("Found a miss on the goal’s done-when: {title}. Filed as {} with a snapshot. {}", rf("issue", iid), took.as_deref().unwrap_or(""))
        } else if misses {
            format!("Found a miss on the goal’s done-when: {title}. Sent to you as {} with a snapshot; the goal stays open until it’s settled.", rf("issue", iid))
        } else if marked.level == blocks::PR {
            let took = took.as_deref().map(|w| format!(" {w}")).unwrap_or_default();
            format!("Found an issue that blocks this task’s PR: {title}. Filed as {} with a snapshot.{took}", rf("issue", iid))
        } else {
            let place = if goal_id.is_some() { "the goal’s backlog" } else { "the backlog" };
            format!("Found an issue: {title}. Added to {place} with a snapshot of what the task was doing.")
        };
        r.log(t.id(), "found", &text, Some(json!({"issue": iid})))?;
    }
    Ok(with(ok(t.as_ref(), None), json!({"issue": rf("issue", iid), "seen": false, "misses_goal": misses, "blocks": marked.level, "held": took})))
}

fn rewrite(screened: &Value) -> Value {
    match screened.get("question").and_then(|q| q.as_str()) {
        Some(q) => json!({"question": q}),
        None => json!({}),
    }
}

fn answered(r: &Report, t: &Row, text: &str, screened: &Value) -> Result<Value> {
    r.log(t.id(), "question", &format!("Asked: {text}"), None)?;
    let src = screened["source"].as_str().unwrap_or("the rules");
    let ans = screened["answer"].as_str().unwrap_or("");
    board::log_event(r.app, t.id(), board::BOARD, "answer", &format!("Answered from {src} without asking you: {ans}"))?;
    Ok(with(ok(Some(t), None), json!({"answer": ans, "source": src})))
}

/// What a `tb question` from this terminal is about: the PR it's visiting (true), else its own open task.
fn asked_about(r: &Report) -> Result<Option<(Row, bool)>> {
    let t = r.task()?;
    if let Some(v) = prflow::visited_by(r.app, r.sid().unwrap_or(""))? {
        if t.as_ref().map(|t| t.id() == v.id()).unwrap_or(true) {
            return Ok(Some((v, true)));
        }
    }
    Ok(t.filter(|t| t.s("status") != Some("done")).map(|t| (t, false)))
}

/// Notes a `tb question` on its task before it's screened. Screening runs outside the transaction and can
/// outlive the call (#798): if the question never gets recorded, `lost_questions` puts it to the owner as
/// written, so the task still shows it's blocked.
fn hold_question(r: &Report) -> Result<Option<(i64, String)>> {
    let text = one_line(&r.b("text"), 2000);
    if text.is_empty() {
        return Ok(None);
    }
    let Some((t, visit)) = asked_about(r)? else { return Ok(None) };
    let id = format!("{:016x}", rand::random::<u64>());
    let mut ctx = board::task_context(&t);
    ctx.insert(
        "asking".into(),
        json!({"id": id, "text": text, "options": r.body.get("options"), "session": r.sid(), "name": r.name(), "visit": visit, "at": now_iso()}),
    );
    board::save_context(r.app, t.id(), &ctx, false)?;
    Ok(Some((t.id(), id)))
}

/// Takes back the hold `hold_question` made. False when it's gone: `lost_questions` already asked it.
fn take_asking(app: &App, task: i64, id: &str) -> Result<bool> {
    let mut ctx = board::task_context(&board::get_task(app, task)?);
    match ctx.get("asking").map(|a| a["id"] == id) {
        None => Ok(false),
        // A newer question took its place; that one is still on its way.
        Some(false) => Ok(true),
        Some(true) => {
            ctx.remove("asking");
            board::save_context(app, task, &ctx, false)?;
            Ok(true)
        }
    }
}

/// Puts a question to the owner: on the PR the terminal is visiting, else on the task, which then waits on
/// them. `wrote` is what the agent wrote when the screener reworded it.
#[allow(clippy::too_many_arguments)]
fn raise_question(app: &App, t: &Row, visit: bool, who: &str, asked: &str, wrote: Option<&str>, options: Option<&Value>, at: Option<&str>) -> Result<()> {
    if visit {
        if !prflow::stopped(app, t, who, asked, true, wrote)? {
            // The board's side of the visit is over (#609), but the agent is still on the PR: its
            // question reaches the owner the same way.
            prflow::note_stop(app, t, who, asked, true, wrote)?;
        }
        return Ok(());
    }
    let mut ctx = board::task_context(t);
    if ctx.remove("step_waiting").is_some() {
        board::save_context(app, t.id(), &ctx, false)?;
    }
    let ask = crate::ask::from_options(asked, options);
    board::update_task(app, t.id(), fields!["status" => "needs", "needs_reason" => "question", "question" => asked, "ask" => ask, "answered_at" => null, "lost" => 0])?;
    let mut line = format!("Asked: {asked}");
    if let Some(w) = wrote {
        line += &format!(" (The agent wrote: “{w}”)");
    }
    board::log_event_full(app, t.id(), who, "question", &line, None, at)?;
    Ok(())
}

fn on_question(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let text = one_line(&r.b("text"), 2000);
    if text.is_empty() {
        return err(400, "A question needs some text.");
    }
    if let Some((id, hold)) = r.asking.clone() {
        if !take_asking(app, id, &hold)? {
            // The call ran so long the board asked it as written already.
            return Ok(ok(Some(&board::get_task(app, id)?), None));
        }
    }
    let t = r.task()?;
    let visiting = prflow::visited_by(app, r.sid().unwrap_or(""))?;
    let screened = r.screened.clone().unwrap_or(json!({}));
    let is_answered = screened["verdict"] == "answered";
    let asked = screened["question"].as_str().map(|s| s.to_string()).unwrap_or_else(|| text.clone());
    let wrote = if asked != text { Some(text.as_str()) } else { None };
    if let Some(v) = &visiting {
        if t.as_ref().map(|t| t.id() == v.id()).unwrap_or(true) {
            if is_answered {
                return answered(r, v, &text, &screened);
            }
            raise_question(app, v, true, &r.name(), &asked, wrote, None, None)?;
            r.set_session_status("needs")?;
            return Ok(with(ok(Some(v), None), rewrite(&screened)));
        }
    }
    if let Some(t) = &t {
        if t.s("status") != Some("done") && is_answered {
            return answered(r, t, &text, &screened);
        }
    }
    if t.is_none() && is_answered {
        // A terminal with no task: the answer goes back to it, with no task to log it on.
        let (src, ans) = (screened["source"].as_str().unwrap_or("the rules"), screened["answer"].as_str().unwrap_or(""));
        app.info(format!("question: {} asked “{}”; answered from {src}", r.name(), one_line(&text, 120)));
        return Ok(with(ok(None, None), json!({"answer": ans, "source": src})));
    }
    r.set_session_status("needs")?;
    let Some(t) = t else { return Ok(with(ok(None, None), json!({"question": asked}))) };
    if t.s("status") == Some("done") {
        return err(
            409,
            format!("{} is done, so the board can't flag a question on it. Ask {} in the terminal instead.", rf("task", t.id()), app.cfg.owner),
        );
    }
    raise_question(app, &t, false, &r.name(), &asked, wrote, r.body.get("options"), Some(&r.at))?;
    Ok(with(ok(Some(&t), None), rewrite(&screened)))
}

/// How long past the screener's own timeout a held question waits for its call before the board asks it.
const LOST_QUESTION_GRACE_SECS: f64 = 45.0;

/// Asks, as written, the questions whose `tb question` call never got as far as recording them: the
/// screener hung or the call failed. Without this the task looks idle while its agent waits on an answer.
pub fn lost_questions(app: &App) -> Result<()> {
    let wait = app.cfg.questions.timeout_secs as f64 + LOST_QUESTION_GRACE_SECS;
    for t in app.db.q("SELECT * FROM tasks WHERE context LIKE '%\"asking\"%'", p![])? {
        let mut ctx = board::task_context(&t);
        let Some(a) = ctx.get("asking").cloned() else { continue };
        if age_secs(a["at"].as_str()).is_some_and(|age| age < wait) {
            continue;
        }
        ctx.remove("asking");
        board::save_context(app, t.id(), &ctx, false)?;
        let t = board::get_task(app, t.id())?;
        let sid = a["session"].as_str().unwrap_or("");
        let visit = a["visit"] == true;
        let still_on = if visit { prflow::flow(&t).s("session") == Some(sid) } else { t.s("status") != Some("done") };
        if !still_on {
            continue;
        }
        let text = a["text"].as_str().unwrap_or("");
        let who = a["name"].as_str().unwrap_or(board::BOARD);
        app.info(format!("{}: asked a question its call lost while screening it", rf("task", t.id())));
        raise_question(app, &t, visit, who, text, None, a.get("options").filter(|o| !o.is_null()), None)?;
        if !sid.is_empty() {
            app.db.x("UPDATE sessions SET status = 'needs' WHERE id = ? AND status != 'gone'", p![sid])?;
        }
    }
    Ok(())
}

/// `tb withdraw`: the agent takes back a question that got its answer another way (the owner said it in the
/// terminal, or the agent found it), so the task stops waiting on the owner.
fn on_withdraw(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let why = one_line(&r.b("why"), 500);
    if why.is_empty() {
        return err(400, "Say how it got answered: tb withdraw \"<how>\".");
    }
    let t = r.task()?;
    if let Some(v) = prflow::visited_by(app, r.sid().unwrap_or(""))? {
        if t.as_ref().map(|t| t.id() == v.id()).unwrap_or(true) {
            prflow::resumed(app, &v)?;
            r.set_session_status("working")?;
            crate::dispatch::clear_alerts(app, Some(v.id()), None)?;
            r.log(v.id(), "status", &format!("Withdrew the question: {why}"), None)?;
            return Ok(ok(Some(&v), None));
        }
    }
    let Some(t) = t else { return Ok(ok(None, None)) };
    if t.s("status") != Some("needs") || t.s("needs_reason") != Some("question") {
        return err(409, format!("{} has no question waiting on {}, so there's nothing to withdraw.", rf("task", t.id()), app.cfg.owner));
    }
    let text = format!("Withdrew the question: {why}");
    // Its terminal closed while it asked (after hours, out of usage): nothing is working on it, so it
    // goes back in the queue to start again from its handoff, as it would have without the question.
    if t.s("session_id").is_none() {
        board::update_task(
            app,
            t.id(),
            crate::fields!["status" => "queued", "needs_reason" => null, "question" => null, "answered_at" => null,
                           "latest" => "Its question was withdrawn. It starts again from its handoff."],
        )?;
        r.log(t.id(), "status", &text, None)?;
        crate::dispatch::clear_alerts(app, Some(t.id()), None)?;
        return Ok(ok(Some(&t), None));
    }
    if t.s("session_id") == r.sid() {
        r.set_session_status("working")?;
    }
    board::set_working(app, &t, &r.name(), Some(&text))?;
    crate::dispatch::clear_alerts(app, Some(t.id()), None)?;
    Ok(ok(Some(&t), None))
}

fn on_wait_for(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    if t.s("status") == Some("done") {
        return err(409, format!("{} is done, so it has nothing left to wait for.", rf("task", t.id())));
    }
    let tasks = r.body.get("tasks").cloned().unwrap_or(Value::Null);
    if tasks.as_str().map(|s| s.trim().eq_ignore_ascii_case("none")).unwrap_or(false) {
        board::update_task(app, t.id(), fields!["waits_for" => null])?;
        waitsfor::clear_merged(app, &board::get_task(app, t.id())?)?;
        r.log(t.id(), "note", "Waits for nothing any more", None)?;
        return Ok(with(ok(Some(&t), Some("It waits for nothing now.".into())), json!({"parked": false})));
    }
    let t = match r.body.get("drop").cloned().filter(|v| !v.is_null()) {
        None => t,
        Some(drop) => {
            let gone = waitsfor::drop(app, &t, &drop)?;
            let names = gone.iter().map(|n| rf("task", *n)).collect::<Vec<_>>().join(", ");
            r.log(t.id(), "note", &format!("No longer waits for {names}"), None)?;
            for n in &gone {
                if let Some(o) = board::find_task(app, Some(*n))? {
                    crate::declined::check(app, &o)?;
                }
            }
            app.wake_runner();
            let t = board::get_task(app, t.id())?;
            if waitsfor::ref_ids(&tasks)?.is_empty() {
                let text = match waitsfor::blocker(app, &t)? {
                    Some(b) => format!("It no longer waits for {names}. {b}"),
                    None => format!("It no longer waits for {names}, and has everything else it waits for."),
                };
                return Ok(with(ok(Some(&t), Some(text)), json!({"parked": false})));
            }
            t
        }
    };
    let Some(wanted) = waitsfor::clean(app, &tasks, Some(&t))? else {
        return err(400, "Say which task this one needs, for example: tb wait-for T14.");
    };
    let mut all: Vec<Value> = waitsfor::ids(&t).into_iter().map(|n| json!(n)).collect();
    all.extend(jloads_arr(Some(&wanted)));
    let merged = waitsfor::clean(app, &Value::Array(all.iter().map(|v| json!(v.to_string())).collect()), Some(&t))?;
    let why = one_line(&r.b("why"), 500);
    board::update_task(app, t.id(), fields!["waits_for" => merged])?;
    let wanted_ids: Vec<i64> = jloads_arr(Some(&wanted)).iter().filter_map(|v| v.as_i64()).collect();
    let until_merged = as_bool(r.body.get("merged"), false);
    if until_merged {
        waitsfor::set_merged(app, &board::get_task(app, t.id())?, &wanted_ids)?;
        // A head-merged PR's commits may be gone from the branch it merged into: look now, not at the next sweep.
        for n in &wanted_ids {
            if let Some(o) = board::find_task(app, Some(*n))? {
                crate::stack_drop::check(app, &o)?;
            }
        }
    }
    let t = board::get_task(app, t.id())?;
    let names = wanted_ids.iter().map(|n| rf("task", *n)).collect::<Vec<_>>().join(", ");
    if waitsfor::blocker(app, &t)?.is_none() {
        let what = if until_merged { "which is merged" } else { "which is ready" };
        r.log(t.id(), "note", &format!("Needs {names}, {what}{}", if why.is_empty() { String::new() } else { format!(": {why}") }), None)?;
        let stacked = waitsfor::stack_on_open(app, &t)?;
        let t = board::get_task(app, t.id())?;
        let mut text = waitsfor::ready_text(app, &t)?;
        let merged_ids = waitsfor::merged_ids(&t);
        let mut open = vec![];
        for n in wanted_ids.iter().filter(|n| Some(**n) != stacked) {
            if !merged_ids.contains(n) && !waitsfor::merged(app, board::find_task(app, Some(*n))?.as_ref())? {
                open.push(rf("task", *n));
            }
        }
        if !open.is_empty() {
            text.push_str(&format!(
                "\nIf you can't build on it until its PR merges, run {} wait-for {} --merged instead.",
                board::tb_cmd(app),
                open.join(" ")
            ));
        }
        return Ok(with(ok(Some(&t), Some(text)), json!({"parked": false})));
    }
    let held = t.s("session_id").filter(|s| !s.is_empty()).map(|s| s.to_string());
    waitsfor::park(app, &t, merged.as_deref().unwrap_or("[]"), &r.name(), &why)?;
    for n in &wanted_ids {
        if let Some(o) = board::find_task(app, Some(*n))? {
            crate::declined::check(app, &o)?;
        }
    }
    let t = board::get_task(app, t.id())?;
    r.set_session_status("idle")?;
    let b = waitsfor::blocker(app, &t)?;
    if let Some(sid) = held.filter(|s| !lines::of(app, s).map(|l| l.is_empty()).unwrap_or(true)) {
        // Its terminal has a line: it waits at the back of it, so it carries on here, not in a new terminal.
        lines::enqueue(app, &t, &sid, lines::Place::Back)?;
        let t = board::get_task(app, t.id())?;
        let next = next_in_line(r, Some(&sid), &format!("{} waits for {names}", rf("task", t.id())))?;
        let moved = next.is_some();
        let text = [b, next].into_iter().flatten().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
        return Ok(with(ok(Some(&t), Some(text)), json!({"parked": true, "moved_on": moved})));
    }
    app.wake_runner();
    Ok(with(ok(Some(&t), b), json!({"parked": true})))
}

/// `tb wait-until <time> --then "<plan>"`: the working task parks itself until a set time (`wait_until.rs`);
/// `none` drops the wait.
fn on_wait_until(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let me = rf("task", t.id());
    let at = r.b("at");
    if crate::scheduled::is_off(&at) {
        let was = crate::wait_until::resume(app, &t, &r.name(), "No longer waits for a set time")?;
        let text = if was { format!("{me} no longer waits for a set time.") } else { format!("{me} wasn't waiting for a set time.") };
        let t = board::get_task(app, t.id())?;
        return Ok(with(ok(Some(&t), Some(text)), crate::wait_until::answer(&t, None)));
    }
    if t.s("status") != Some("working") || t.b("lost") {
        return err(409, format!("{me} isn't working, so it has nothing to wait on. Only a working task waits until a set time."));
    }
    if t.s("session_id") != r.sid() {
        return err(409, format!("Only {me}'s own terminal can park it until a set time."));
    }
    let plan = one_line(&r.b("then"), 500);
    if plan.is_empty() {
        return err(400, "Say what it does when it resumes, for example: --then \"read the nightly build's result and fix what failed\".");
    }
    let when = crate::wait_until::parse(&at, now_ts())?;
    let iso = crate::wait_until::park(app, &t, when, &plan, &r.name())?;
    let t = board::get_task(app, t.id())?;
    let text = crate::wait_until::parked_text(app, &t, &iso);
    Ok(with(ok(Some(&t), Some(text)), crate::wait_until::answer(&t, Some(&iso))))
}

pub fn finish_task(app: &App, t: &Row, who: &str, summary: &str, failed: bool, at: Option<&str>) -> Result<Row> {
    let mut text = one_line(summary, 2000);
    if text.is_empty() {
        text = if failed { "No reason given".into() } else { "Done".into() };
    }
    board::update_task(
        app,
        t.id(),
        fields!["status" => "done", "finished_at" => now_iso(), "summary" => text, "failed" => failed as i64, "lost" => 0,
                "needs_reason" => null, "question" => null, "answered_at" => null, "start_job" => null,
                "line_session" => null, "line_pos" => null,
                "latest" => if failed { format!("Stopped: {text}") } else { text.clone() }],
    )?;
    board::log_event_full(app, t.id(), who, "status", &if failed { format!("Failed: {text}") } else { format!("Marked done: {text}") }, None, at)?;
    let mut ctx = board::task_context(&board::get_task(app, t.id())?);
    if ctx.remove("outside").is_some() {
        board::save_context(app, t.id(), &ctx, false)?;
    }
    crate::dispatch::clear_alert_key(app, &outside_key(t.id()))?;
    let t = board::get_task(app, t.id())?;
    deliver::drop(app, t.id(), "the task is done")?;
    if let (Some(gid), false) = (t.i("goal_id"), failed) {
        let have: Vec<String> = board::goal_notes(app, gid)?.iter().map(|n| n.st("text").trim().to_lowercase()).collect();
        for d in str_list(board::task_context(&t).get("decisions")) {
            if !have.contains(&d.trim().to_lowercase()) {
                board::add_goal_note(app, gid, "decision", d.trim(), Some(&rf("task", t.id())), false, None)?;
            }
        }
    }
    if !failed {
        // A member of a same-pr group follows the anchor's PR, which it links but doesn't own.
        let pr = crate::samepr::pr_task(app, &t)?;
        let in_review = prflow::IN_CODE_REVIEW.contains(&pr.s("pr_phase").unwrap_or("")) && board::pr_still_open(&pr);
        if let Some(why) = t.s("no_pr").filter(|w| !w.is_empty() && t.i("pr_num").is_none()) {
            // `tb submit --no-pr`: a ticket that shipped on another task goes back to QA with the summary;
            // otherwise it's withdrawn, with the reason and the summary as its comment.
            let shipped = board::ticket_shipped(app, &t)?;
            if shipped || !app.cfg.jira.canceled.is_empty() {
                if shipped {
                    board::jira_keep_in_step(app, &t, Some(&app.cfg.jira.merged.clone()), Some(&text))?;
                } else {
                    board::jira_keep_in_step(app, &t, Some(&app.cfg.jira.canceled.clone()), Some(&format!("PR canceled: {why}\n\n{text}")))?;
                }
                app.wake_runner();
                return Ok(t);
            }
        }
        let target = if !projects::task_ships_pr(app, &t)? {
            // A task that doesn't ship a PR only comments on its ticket.
            None
        } else if in_review {
            Some(app.cfg.jira.in_review.clone())
        } else if pr.i("pr_num").is_none() && !app.cfg.jira.done.is_empty() {
            Some(app.cfg.jira.done.clone())
        } else {
            None
        };
        board::jira_keep_in_step(app, &t, target.as_deref(), Some(&text))?;
    }
    app.wake_runner();
    Ok(t)
}

fn on_done(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let Some(t) = r.task()?.or(prflow::visited_by(r.app, r.sid().unwrap_or(""))?) else { return Ok(ok(None, None)) };
    if board::handed_in(&t) {
        return Ok(ok(Some(&t), None));
    }
    crate::human::refuse_agent_finish(r.app, &t)?;
    let summary = { let s = r.b("summary"); if s.is_empty() { r.b("text") } else { s } };
    let pr_arg = r.b("pr");
    let pr = find_pr(&pr_arg).or_else(|| find_pr(&summary));
    if !pr_arg.is_empty() && find_pr(&pr_arg).is_none() {
        return err(400, "That isn't a pull request link (GitHub, GitLab or Bitbucket).");
    }
    if let Some(pr) = pr.as_ref().filter(|_| !has(t.s("pr_repo")) && r.b("no_pr").trim().is_empty()) {
        prflow::refuse_other_repo(r.app, &t, pr)?;
    }
    let human = r.b("human");
    let human_min = match human.trim() {
        "" => None,
        h => Some(parse_minutes(h).ok_or_else(|| ApiError::new(400, "Give the human estimate as a length of time, like 3h, 90m or 1h30m."))?),
    };
    if let Some(m) = human_min {
        board::update_task(r.app, t.id(), fields!["human_min" => m])?;
    }
    let no_pr = one_line(&r.b("no_pr"), NO_PR_MAX);
    if !no_pr.is_empty() {
        if !pr_arg.is_empty() || has(t.s("pr_url")) {
            return err(400, format!("{} has a PR, so it can't finish without one.", rf("task", t.id())));
        }
        if !projects::task_ships_pr(r.app, &t)? {
            return err(409, format!("{} doesn't end in a PR, so there's none to cancel: finish with tb submit \"<summary>\".", rf("task", t.id())));
        }
        crate::stack::refuse_no_pr(r.app, &t)?;
        board::update_task(r.app, t.id(), fields!["no_pr" => no_pr])?;
        r.log(t.id(), "status", &format!("PR canceled: {no_pr}"), None)?;
    }
    let note = clip(r.b("merged_note").trim(), crate::merged_note::MAX);
    if !note.is_empty() {
        board::update_task(r.app, t.id(), fields!["merged_note" => note])?;
        r.log(t.id(), "status", "Wrote the note for testers", None)?;
    }
    let no_evidence = one_line(&r.b("no_evidence"), 1000);
    if !no_evidence.is_empty() {
        board::update_task(r.app, t.id(), fields!["no_evidence" => no_evidence])?;
        r.log(t.id(), "status", &format!("No evidence: {no_evidence}"), None)?;
    }
    crate::fixes::record(r.app, &t, &crate::fixes::named(&r.body)?, &r.name())?;
    let pr = if no_pr.is_empty() { pr } else { None };
    if let Some(pr) = pr {
        if !prflow::link_pr(r.app, &t, &pr, &r.name())? && !pr_arg.is_empty() {
            crate::samepr::join_owner(r.app, &t, &pr, &r.name())?;
        }
    }
    if !r.spooled {
        crate::declined::refuse_stranding(r.app, &board::get_task(r.app, t.id())?)?;
    }
    if let Some(text) = crate::design::done_text(r.app, &t)?.or(crate::research::done_text(r.app, &t)?) {
        r.log(t.id(), "status", &text, None)?;
    }
    let t = board::get_task(r.app, t.id())?;
    let at = r.at.clone();
    // A failed task handed in later let go of its terminal's line when it failed: that terminal stays put.
    let held = t.s("session_id").filter(|_| !t.b("failed")).map(|s| s.to_string());
    let t = finish_task(r.app, &t, &r.name(), &summary, false, Some(&at))?;
    let next = next_in_line(r, held.as_deref(), &format!("{} is done", rf("task", t.id())))?;
    Ok(with(ok(Some(&t), next), json!({"pr_url": t.v("pr_url")})))
}

/// Once terminal `held`'s task is done, fails or parks, moves it on to the next task in its line: the
/// text that brings this terminal's agent onto it, or, for another terminal or a report sent late, a
/// message delivered there. A next task whose worktree slot is claimed first gets its text after the
/// transaction (`handle`): an empty one here.
fn next_in_line(r: &Report, held: Option<&str>, why: &str) -> Result<Option<String>> {
    let Some(held) = held.filter(|h| !h.is_empty()) else { return Ok(None) };
    if Some(held) != r.sid() || r.spooled {
        lines::deliver_next(r.app, held, why)?;
        return Ok(None);
    }
    let Some(moved) = lines::advance(r.app, held, r.claude.as_deref(), why)? else { return Ok(None) };
    r.set_session_status("working")?;
    match moved {
        lines::Moved::Now(_, text) => Ok(Some(text)),
        lines::Moved::Later(l) => {
            *r.line_later.borrow_mut() = Some(l);
            Ok(Some(String::new()))
        }
    }
}

/// How long `tb submit --no-pr`'s reason may be: one short line.
pub const NO_PR_MAX: usize = 100;

/// What `tb submit` refuses before anything opens or finishes: a blank or long `--no-pr`; a task that ends
/// in a PR and has none, finishing without `--pr-body` or `--no-pr` (unless its repo has no remote at all; a
/// remote the board can't read still counts); a task with a design attached finishing with no evidence
/// and no `--no-evidence`; and a design task with no design attached.
/// Why a PR can't go up for a task with no Jira ticket, and the way out.
pub fn no_ticket_refusal(t: &Row) -> String {
    let me = rf("task", t.id());
    format!(
        "Every PR needs a Jira ticket, and {me} has none. Link one with tb task set {me} --jira ABC-123 (or ask the Jira desk with --jira new), \
         put the key in the PR title, then run tb submit again."
    )
}

fn done_refusals(r: &Report, t: Option<&Row>) -> Result<()> {
    let app = r.app;
    let Some(t) = t.filter(|t| !board::handed_in(t)) else { return Ok(()) };
    let me = rf("task", t.id());
    let tb = board::tb_cmd(app);
    if let Some(raw) = r.body.get("no_pr").filter(|v| !v.is_null()) {
        let why = one_line(raw.as_str().unwrap_or(""), 100_000);
        if why.is_empty() {
            return err(400, format!("Say why {me} finishes without its PR: {tb} submit \"<summary>\" --no-pr \"<why>\"."));
        }
        if why.chars().count() > NO_PR_MAX {
            return err(400, format!("Keep the --no-pr reason to one short line ({NO_PR_MAX} characters or fewer); put the rest in the summary."));
        }
    }
    let no_pr = !r.b("no_pr").is_empty();
    let summary = { let s = r.b("summary"); if s.is_empty() { r.b("text") } else { s } };
    let has_pr = find_pr(&r.b("pr")).or_else(|| find_pr(&summary)).is_some() || has(t.s("pr_url")) || !r.b("pr_body").is_empty();
    if !no_pr && !has_pr && projects::task_ships_pr(app, t)? && projects::has_remote(app, &t.st("project"))? != Some(false) {
        return err(
            409,
            format!(
                "{me} ends in a PR, and it has none yet. Finish with {tb} submit \"<summary>\" --pr-body <file> (the board opens the PR), \
                 --pr <link> for one that was open before the task, or --no-pr \"<why>\" if it won't have one."
            ),
        );
    }
    if !no_pr && has_pr && !r.spooled && crate::jira::pr_needs_ticket(app, t)? {
        return err(409, no_ticket_refusal(t));
    }
    if !no_pr && !r.spooled && !has(t.s("pr_repo")) {
        if let Some(why) = find_pr(&r.b("pr")).or_else(|| find_pr(&summary)).and_then(|pr| prflow::merged_early(app, t, &pr, r.cwd.as_deref().unwrap_or(""))) {
            return err(409, why);
        }
        // Only a PR open before the task may be linked: the board opens the task's own. The owner may link
        // one from elsewhere.
        let given = find_pr(&r.b("pr")).or_else(|| find_pr(&summary));
        if let Some(pr) = given.filter(|_| from_agent(r, t)) {
            if projects::task_ships_pr(app, t)? {
                if let Some(why) = prflow::opened_after_start(app, t, &pr) {
                    return err(409, why);
                }
            }
        }
    }
    if !no_pr && !r.spooled && r.b("merged_note").trim().is_empty() && !crate::merged_note::has_note(t) && crate::merged_note::needed(app, t)? {
        return err(409, crate::merged_note::refusal(app, t));
    }
    if !r.spooled {
        if let Some(repo) = uncommitted_new_repo(app, t)? {
            return err(
                409,
                format!(
                    "Nothing in {repo} is committed yet, so {me}'s work there isn't saved and the next task can't start from it. \
                     Commit its files, then run {tb} submit again."
                ),
            );
        }
    }
    let fixes = crate::fixes::named(&r.body)?;
    crate::fixes::check(app, t, &fixes)?;
    if !r.spooled {
        crate::goal_check::refusal(app, t, &fixes)?;
    }
    if fixes.is_empty() && !r.spooled {
        crate::fixes::ask_once(app, t, r.cwd.as_deref())?;
    }
    // A design task's design is what it delivers: it needs one attached, and no evidence of building to it.
    if crate::design::is(t) {
        return crate::design::refuse_bare_submit(app, t);
    }
    if crate::research::is(t) {
        return crate::research::refuse_bare_submit(app, t);
    }
    let atts = board::attachments(app, Some(t.id()), None)?;
    let design = atts.iter().find(|a| a["kind"] == "design");
    let evidence = atts.iter().any(|a| a["kind"] == "evidence" || a["kind"] == "results");
    if let Some(d) = design {
        if !evidence && r.b("no_evidence").is_empty() && !has(t.s("no_evidence")) {
            return err(
                409,
                format!(
                    "{me} has a design attached ({}), so it finishes with evidence that matches it: {tb} attach <screenshot or link> --kind evidence, \
                     or {tb} submit \"<summary>\" --no-evidence \"<why>\".",
                    d["title"].as_str().unwrap_or("design")
                ),
            );
        }
    }
    Ok(())
}

/// The task's repository when it has no commits yet but has files in it: work that would be lost.
fn uncommitted_new_repo(app: &App, t: &Row) -> Result<Option<String>> {
    let Some(repo) = crate::worktrees::repo_of(app, t)?.filter(|r| std::path::Path::new(r).join(".git").exists()) else { return Ok(None) };
    if crate::worktrees::has_commits(&repo) {
        return Ok(None);
    }
    let status = crate::worktrees::git(&repo, &["status", "--porcelain"], crate::worktrees::GIT_SECS);
    Ok((status.code == 0 && !status.out.trim().is_empty()).then_some(repo))
}

/// `task.finishing`'s hooks, before `tb submit` (outside the transaction: a hook may call `tb`). A stop is
/// refused back to the agent with the reason, and noted on the task.
fn finishing(r: &Report) -> Result<()> {
    let app = r.app;
    let Some(t) = r.task()? else { return Ok(()) };
    if board::handed_in(&t) {
        return Ok(());
    }
    let summary = { let s = r.b("summary"); if s.is_empty() { r.b("text") } else { s } };
    let with_pr = (find_pr(&r.b("pr")).or_else(|| find_pr(&summary)).is_some() || board::pr_still_open(&t)) && r.b("no_pr").trim().is_empty();
    let before: &[steps::Before] = if with_pr { &[steps::Before::Pr, steps::Before::Done] } else { &[steps::Before::Done] };
    let head = r.git.s("sha").filter(|h| !h.is_empty()).map(|h| h.to_string());
    let left = steps::missing_at(app, &t, before, head.as_deref())?;
    if !left.is_empty() {
        if r.spooled {
            let line = format!("Not finished: {} waits for {}", rf("task", t.id()), steps::names(&left));
            app.db.tx(|| crate::dispatch::add_alert(app, &line, Some(t.id()), t.i("goal_id"), None, None).map(|_| ()))?;
        }
        return err(409, steps::refusal_at(app, &t, "finishing", &left, head.as_deref()));
    }
    let here = if r.away(&t)? { None } else { r.cwd.as_deref() };
    if let Some(why) = crate::comments::task_refusal(app, &t, here, "finishing")? {
        return err(409, why);
    }
    let done = json!({"summary": summary, "pr": r.b("pr")});
    let d = hooks::gate(app, "task.finishing", &t, json!({"by": r.name(), "done": done}));
    if d == hooks::Decision::Go {
        return Ok(());
    }
    let line = d.said("Stopped from finishing");
    app.db.tx(|| {
        hooks::note(app, t.id(), &line)?;
        if r.spooled {
            crate::dispatch::add_alert(app, &format!("{}: {line}", rf("task", t.id())), Some(t.id()), t.i("goal_id"), None, None)?;
        }
        Ok(())
    })?;
    err(409, format!("{line}. The task is still open: deal with that, then run tb submit again."))
}

/// Is this report from the terminal working on the task (rather than the owner's, elsewhere)?
fn from_agent(r: &Report, t: &Row) -> bool {
    r.sid().is_some() && r.sid() == t.s("session_id")
}

/// `tb step done` / `tb step run`: a step passed, or its check or script failed (`ok: false`).
fn on_step(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let step = steps::find(app, &t, &r.b("name"))?;
    drop_stale_pin(r, &t)?;
    let t = board::get_task(app, t.id())?;
    let tb = board::tb_cmd(app);
    // `tb step skip`: a skippable step passes on this head without being done, with the reason on the task.
    let skip = as_bool(r.body.get("skip"), false);
    let why = one_line(&r.b("why"), 2000);
    if skip && !step.skippable {
        return err(409, format!("“{}” isn't skippable: {}.", step.name, step.how(&tb)));
    }
    if skip && why.is_empty() {
        return err(400, format!("Say why “{}” doesn't apply: {tb} step skip \"{}\" --why \"<reason>\".", step.name, step.name));
    }
    if step.owner && from_agent(r, &t) && !skip {
        return err(409, format!("“{}” is {} step: {}.", step.name, app.cfg.owners(), step.how(&tb)));
    }
    if !step.run.is_empty() && r.b("via") != "run" && !skip {
        return err(400, format!("“{}” is a script: {}.", step.name, step.how(&tb)));
    }
    let passed = skip || as_bool(r.body.get("ok"), true);
    let note = one_line(&r.b("note"), 2000);
    let output = clip(r.b("output").trim(), 4000);
    let text = match (passed, note.is_empty()) {
        _ if skip => format!("Step skipped: {}: {why}", step.name),
        (true, true) => format!("Step done: {}", step.name),
        (true, false) => format!("Step done: {}: {note}", step.name),
        (false, _) => format!("Step didn't pass: {}{}", step.name, if note.is_empty() { String::new() } else { format!(": {note}") }),
    };
    let mut data = json!({"name": step.name, "before": step.before.as_str(), "ok": passed, "note": note, "output": output});
    if skip {
        data["skipped"] = json!(true);
        data["why"] = json!(why);
    }
    let head = { let h = r.b("head"); if h.is_empty() { r.git.st("sha") } else { h } };
    if !head.is_empty() {
        data["head"] = json!(head);
    }
    if let Some(res) = steps::clean_result(r.body.get("result")) {
        data["result"] = res;
    }
    r.log(t.id(), "step", &text, Some(data))?;
    board::update_task(app, t.id(), fields!["latest" => one_line(&text, 200)])?;
    let left: Vec<String> = steps::missing(app, &t, &[steps::Before::Pr, steps::Before::Done])?.into_iter().map(|s| s.name).collect();
    Ok(with(ok(Some(&t), None), json!({"step": step.name, "passed": passed, "left": left})))
}

/// `tb step triage`: an answer to one finding of a step's latest round (fixed, answered, dismissed),
/// optionally pointing at the commit that deals with it.
fn on_step_triage(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let step = steps::find(app, &t, &r.b("name"))?;
    let finding = one_line(&r.b("finding"), 80);
    let state = r.b("state").to_lowercase();
    if !steps::TRIAGE_STATES.contains(&state.as_str()) {
        return err(400, format!("A finding is {}.", steps::TRIAGE_STATES.join(", ")));
    }
    let latest = steps::results(app, &t)?.into_iter().find(|x| x["name"] == json!(step.name));
    let known = latest.as_ref().and_then(|l| l["findings"].as_array().cloned()).unwrap_or_default();
    if !known.iter().any(|f| f["id"].as_str() == Some(finding.as_str())) {
        let ids: Vec<String> = known.iter().filter_map(|f| f["id"].as_str().map(|s| s.to_string())).collect();
        return err(
            400,
            if ids.is_empty() {
                format!("“{}”'s last round has no findings to triage.", step.name)
            } else {
                format!("“{finding}” isn't one of “{}”'s findings: {}.", step.name, ids.join(", "))
            },
        );
    }
    let note = one_line(&r.b("note"), 1000);
    let commit = one_line(&r.b("commit"), 64);
    let mut text = format!("{}: {finding} is {state}", step.name);
    if !commit.is_empty() {
        text += &format!(" in {}", commit.chars().take(12).collect::<String>());
    }
    if !note.is_empty() {
        text += &format!(": {note}");
    }
    r.log(t.id(), "step_triage", &text, Some(json!({"name": step.name, "finding": finding, "state": state, "note": note, "commit": commit})))?;
    let t = board::get_task(app, t.id())?;
    let open = steps::results(app, &t)?.into_iter().find(|x| x["name"] == json!(step.name)).map(|x| x["open"].clone()).unwrap_or(json!(0));
    Ok(with(ok(Some(&t), None), json!({"step": step.name, "finding": finding, "state": state, "open": open})))
}

/// `tb step aim`: saves where the task's rounds look (a worktree, a branch, a pinned commit), so later
/// rounds and the gates follow it; `clear` drops it.
fn on_step_aim(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let mut ctx = board::task_context(&t);
    let mut aim: serde_json::Map<String, Value> = ["worktree", "branch", "sha", "tip"]
        .iter()
        .filter_map(|k| Some((k.to_string(), json!(one_line(r.body.get(*k)?.as_str()?, 400)))))
        .filter(|(_, v)| v.as_str().is_some_and(|s| !s.is_empty()))
        .collect();
    // A pin keeps its branch's tip, so it's dropped once the branch moves on (`steps::aim_now`).
    match (aim.contains_key("sha"), aim.get("branch").and_then(|b| b.as_str()).map(|b| b.to_string())) {
        (false, _) => {
            aim.remove("tip");
        }
        (true, Some(b)) if !aim.contains_key("tip") => {
            if let Some(tip) = steps::branch_tip(&t, &Value::Object(aim.clone()), &b) {
                aim.insert("tip".into(), json!(tip));
            }
        }
        _ => {}
    }
    let text = if as_bool(r.body.get("clear"), false) || aim.is_empty() {
        if ctx.remove("step_aim").is_none() {
            return Ok(with(ok(Some(&t), None), json!({"aim": null})));
        }
        "Rounds look at the agent's checkout again".to_string()
    } else {
        let mut bits = vec![];
        if let Some(b) = aim.get("branch").and_then(|v| v.as_str()) {
            bits.push(b.to_string());
        }
        if let Some(s) = aim.get("sha").and_then(|v| v.as_str()) {
            bits.push(format!("at {}", s.chars().take(12).collect::<String>()));
        }
        if let Some(w) = aim.get("worktree").and_then(|v| v.as_str()) {
            bits.push(format!("in {w}"));
        }
        ctx.insert("step_aim".into(), Value::Object(aim.clone()));
        format!("Rounds aimed at {}", bits.join(" "))
    };
    board::save_context(app, t.id(), &ctx, false)?;
    r.log(t.id(), "status", &text, None)?;
    let t = board::get_task(app, t.id())?;
    Ok(with(ok(Some(&t), None), json!({"aim": steps::aim_now(&t), "head": steps::aim_head(&t)})))
}

/// Drops a saved pin once its branch has moved on (`steps::aim_now`), with a line on the task saying so.
fn drop_stale_pin(r: &mut Report, t: &Row) -> Result<()> {
    let now = steps::aim_now(t);
    let Some(sha) = now["dropped"].as_str() else { return Ok(()) };
    let mut ctx = board::task_context(t);
    let mut kept = now.clone();
    if let Some(o) = kept.as_object_mut() {
        o.remove("dropped");
    }
    let branch = now["branch"].as_str().unwrap_or("its branch").to_string();
    if kept.as_object().is_some_and(|o| o.is_empty()) {
        ctx.remove("step_aim");
    } else {
        ctx.insert("step_aim".into(), kept);
    }
    board::save_context(r.app, t.id(), &ctx, false)?;
    let short: String = sha.chars().take(12).collect();
    r.log(t.id(), "status", &format!("Rounds no longer pinned at {short}: {branch} has moved on since"), None)?;
    Ok(())
}

/// `tb step publish`: a step's publish script ran for the head it passed on (after a rebase's push, say).
fn on_step_publish(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let step = steps::find(app, &t, &r.b("name"))?;
    if step.publish.trim().is_empty() {
        return err(400, format!("“{}” has nothing to publish.", step.name));
    }
    let passed = as_bool(r.body.get("ok"), true);
    let head = r.b("head");
    let short: String = head.chars().take(12).collect();
    let at = if short.is_empty() { String::new() } else { format!(" for {short}") };
    let text = if passed { format!("Published {}{at}", step.name) } else { format!("Couldn't publish {}{at}", step.name) };
    let output = clip(r.b("output").trim(), 4000);
    r.log(t.id(), "status", &text, Some(json!({"name": step.name, "publish": true, "ok": passed, "head": head, "output": output})))?;
    Ok(with(ok(Some(&t), None), json!({"step": step.name, "passed": passed, "head": head})))
}

/// Puts the task in Needs you for a step, as a question the owner answers or acknowledges.
fn wait_on_owner(r: &Report, t: &Row, step: &steps::Step, question: &str, failed: bool) -> Result<()> {
    let app = r.app;
    let mut ctx = board::task_context(t);
    ctx.insert("step_waiting".into(), json!(step.name));
    ctx.insert("step_failed".into(), json!(failed));
    board::save_context(app, t.id(), &ctx, false)?;
    board::update_task(app, t.id(), fields!["status" => "needs", "needs_reason" => "question", "question" => question, "answered_at" => null, "lost" => 0])?;
    r.log(t.id(), "question", &format!("Asked: {question}"), None)?;
    r.set_session_status("needs")?;
    crate::dispatch::add_alert(app, &format!("{}: {question}", rf("task", t.id())), Some(t.id()), t.i("goal_id"), None, None)
}

/// `tb step ask`: the agent reached one of the owner's steps; the task waits for them.
fn on_step_ask(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let step = steps::find(app, &t, &r.b("name"))?;
    if !step.owner {
        return err(400, format!("“{}” is yours to do: {}.", step.name, step.how(&board::tb_cmd(app))));
    }
    if steps::recorded(app, t.id())?.contains(&steps::key(&step.name)) {
        return Ok(with(ok(Some(&t), None), json!({"step": step.name, "already": true})));
    }
    // The head, branch and worktree tb resolved (as for tb step done): kept for the take handoff too.
    let given: serde_json::Map<String, Value> = ["head", "branch", "worktree"]
        .iter()
        .map(|k| (k.to_string(), r.b(k).trim().to_string()))
        .filter(|(_, x)| !x.is_empty())
        .map(|(k, x)| (k, json!(x)))
        .collect();
    let t = if given.is_empty() {
        t
    } else {
        let mut ctx = board::task_context(&t);
        ctx.insert("step_asked".into(), Value::Object(given.clone()));
        board::save_context(app, t.id(), &ctx, false)?;
        board::get_task(app, t.id())?
    };
    let mut vars = steps::vars_at(app, &t, given.get("head").and_then(|h| h.as_str()));
    for (k, x) in &given {
        vars.insert(k.clone(), x.as_str().unwrap_or_default().to_string());
    }
    let s = step.filled(&vars);
    let mut q = format!("Step “{}”", s.name);
    if !s.prompt.trim().is_empty() {
        q += &format!(": {}", s.prompt.trim().trim_end_matches('.'));
    }
    if !s.open.is_empty() {
        q += &format!(" (at {})", s.open);
    }
    wait_on_owner(r, &t, &step, &format!("{q}. Press Done once it's done."), false)?;
    Ok(with(ok(Some(&t), None), json!({"step": step.name, "open": s.open})))
}

/// What the owner is asked when a step can't pass.
fn step_fail_ask(step: &steps::Step, why: &str) -> String {
    format!("Step “{}” can't pass: {why}. Answer, or skip the step.", step.name)
}

/// What the question screener reads for a `tb step fail`: the ask, what the step is and who can skip it,
/// so a rule about that kind of step (or failure) can settle it.
fn step_fail_screened(app: &App, step: &steps::Step, why: &str) -> String {
    let mut q = step_fail_ask(step, why);
    if !step.prompt.trim().is_empty() {
        q += &format!("\n\nThe step asks: {}", one_line(&step.prompt, 1000));
    }
    q += &if step.skippable {
        "\nThe agent may skip it itself with tb step skip when it doesn't apply.".to_string()
    } else {
        format!("\nOnly {} can skip it.", app.cfg.owner)
    };
    q
}

/// The rule or lesson that says what to do about a failing step, unless the agent overrode it
/// (`tb step fail --override`) or the report was saved while the board was down and its agent has moved on.
fn step_fail_rule(r: &Report, t: &Row, step: &steps::Step) -> Option<steps::StepRule> {
    if r.spooled || r.body["override"].as_bool().unwrap_or(false) {
        return None;
    }
    steps::rule_for(r.app, t, step)
}

/// `tb step fail`: a step can't pass. A step a rule or lesson covers is refused with that rule, unless
/// overridden (#1146). When the owner's rules settle what to do (screened before the transaction, as
/// `tb question` is), the board answers and the task carries on; otherwise the task waits for the
/// owner's answer (or their skip).
fn on_step_fail(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    let step = steps::find(app, &t, &r.b("name"))?;
    let why = one_line(&r.b("why"), 2000);
    if why.is_empty() {
        return err(400, "Say why the step can't pass (--why).");
    }
    if let Some(rule) = step_fail_rule(r, &t, &step) {
        return err(409, steps::rule_refusal(&board::tb_cmd(app), &step.name, &rule));
    }
    let ask = step_fail_ask(&step, &why);
    if let Some(s) = r.screened.clone().filter(|s| s["verdict"] == "answered") {
        let v = answered(r, &t, &ask, &s)?;
        return Ok(with(v, json!({"step": step.name})));
    }
    wait_on_owner(r, &t, &step, &ask, true)?;
    Ok(with(ok(Some(&t), None), json!({"step": step.name})))
}

fn on_fail(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let Some(t) = r.task()? else { return Ok(ok(None, None)) };
    if t.s("status") == Some("done") {
        return Ok(ok(Some(&t), None));
    }
    crate::human::refuse_agent_finish(r.app, &t)?;
    let reason = { let s = r.b("reason"); if s.is_empty() { r.b("text") } else { s } };
    let at = r.at.clone();
    let held = t.s("session_id").map(|s| s.to_string());
    let t = finish_task(r.app, &t, &r.name(), &reason, true, Some(&at))?;
    let next = next_in_line(r, held.as_deref(), &format!("{} stopped", rf("task", t.id())))?;
    Ok(ok(Some(&t), next))
}

fn on_take(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    if !body_has(&r.body, "task") {
        return err(400, "Say which task to take, for example: tb take T12.");
    }
    let t = board::get_task(app, need_ref(&r.body["task"], "task")?)?;
    let Some(sid) = r.sid.clone() else { return err(400, "tb take only works inside a Midna terminal.") };
    if prflow::visit_terminal(app, &t, &sid)? {
        prflow::picked_up(app, &t, &sid, &r.name())?;
        let tr = rf("task", t.id());
        let text = format!(
            "{tr} is already submitted, and this terminal is its PR #{} visit: it stays done. Finish here with tb pr wait {tr}.",
            t.i0("pr_num")
        );
        return Ok(ok(Some(&board::get_task(app, t.id())?), Some(text)));
    }
    let reopening =t.s("status") == Some("done") && board::pr_still_open(&t);
    let already = t.s("session_id") == Some(sid.as_str()) && matches!(t.s("status"), Some("working") | Some("needs")) && !t.b("lost");
    if !already {
        let how = if reopening { format!("Taken back for PR #{}", t.i0("pr_num")) } else { "Taken".into() };
        if let Err(why) = board::claim(app, &t, &sid, r.claude.as_deref(), None, &how, true)? {
            return err(409, why);
        }
    }
    if reopening {
        crate::dispatch::clear_alerts(app, Some(t.id()), None)?;
        // The owner hasn't seen the changes that come next: until a peer is asked, their review mark goes, so
        // the PR waits for their look again. With peers already on it, it goes to re-review as it is.
        let f = jloads_obj(t.s("pr_flow"));
        if !f.contains_key("asked") {
            prflow::merge_flow(app, t.id(), fields!["reviewed" => null, "review_alerted" => null])?;
        }
    }
    let t = board::get_task(app, t.id())?;
    // Lent before the handoff is built, so it names them, the same as a runner start.
    crate::devices::lend(app, &t)?;
    let c = r.handoff_for(&t)?;
    Ok(ok(Some(&t), Some(c)))
}

/// Why the terminal can't leave `t` for another task now: it's waiting on the owner.
fn cant_switch(t: &Row) -> Option<String> {
    let tr = rf("task", t.id());
    (t.s("status") == Some("needs") && t.s("needs_reason") == Some("question"))
        .then(|| format!("{tr} waits here for the owner's answer (a question or a step); switch once that's in."))
}

/// `tb switch T<n>`: this terminal takes a task from its line; the one it's on waits here to resume.
fn on_switch(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(sid) = r.sid.clone() else { return err(400, "tb switch only works inside a Midna terminal.") };
    if !body_has(&r.body, "to") {
        return err(400, "Say which task to switch to, for example: tb switch T12.");
    }
    let t = board::get_task(app, need_ref(&r.body["to"], "task")?)?;
    let tr = rf("task", t.id());
    if t.s("line_session") != Some(sid.as_str()) || t.s("status") != Some("queued") {
        return err(409, format!("{tr} isn't in this terminal's line. tb line shows what is; tb take {tr} takes any other task."));
    }
    let cur = board::task_for_session(app, Some(&sid))?;
    if let Some(cur) = &cur {
        if let Some(why) = cant_switch(cur) {
            return err(409, why);
        }
        r.update_where(cur, false)?;
    }
    if let Err(why) = board::claim(app, &t, &sid, r.claude.as_deref(), None, "Switched to", false)? {
        return err(409, why);
    }
    let t = board::get_task(app, t.id())?;
    crate::devices::lend(app, &t)?;
    waitsfor::started(app, &t)?;
    let mut c = r.handoff_for(&board::get_task(app, t.id())?)?;
    if let Some(cur) = &cur {
        c = format!("{} waits here to resume once {tr} is done.\n\n{c}", rf("task", cur.id()));
    }
    Ok(ok(Some(&t), Some(c)))
}

/// `tb move [T<n>]`: on the owner's word, the task this terminal is on starts again in a new terminal of
/// its own, from its handoff (checkpoints and notes) and in the slot it holds; this terminal is left on
/// no task, for the owner's other work.
fn on_move(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(sid) = r.sid.clone() else { return err(400, "tb move only works inside a Midna terminal.") };
    let t = if body_has(&r.body, "task") {
        board::get_task(app, need_ref(&r.body["task"], "task")?)?
    } else {
        match board::task_for_session(app, Some(&sid))? {
            Some(t) => t,
            None => return err(409, "This terminal isn't on a task, so there's nothing to move."),
        }
    };
    let tr = rf("task", t.id());
    if t.s("session_id") != Some(sid.as_str()) || !matches!(t.s("status"), Some("working") | Some("needs")) {
        return err(409, format!("{tr} isn't the task this terminal is on, so it can't move from here. tb status shows which is."));
    }
    if t.s("status") == Some("needs") && t.s("needs_reason") == Some("question") {
        return err(409, format!("{tr} waits here for the owner's answer (a question or a step); move it once that's in."));
    }
    if crate::startword::owners_move_word(app, &sid, t.id())?.is_none() {
        return err(403, format!("Only {} moves a task to another terminal, and they haven't told you to move {tr} in this terminal. Ask them.", app.cfg.owner));
    }
    r.update_where(&t, false)?;
    let slot = crate::slots::held(app, &t)?.map(|s| s.st("path"));
    let from = r.name();
    app.db.tx(|| {
        deliver::drop(app, t.id(), "the task moved to a terminal of its own")?;
        lines::leave(app, &t)?;
        board::update_task(
            app,
            t.id(),
            fields!["session_id" => null, "status" => "queued", "needs_reason" => null, "question" => null, "lost" => 0,
                    "start_job" => null, "pickup" => "new", "pickup_session" => null, "start_tries" => 0, "retry_at" => null],
        )?;
        board::log_event(app, t.id(), &from, "status", &format!("Moved out of {from} to a terminal of its own, on {}'s word", app.cfg.owner))?;
        crate::runner::start_task(app, &board::get_task(app, t.id())?, "new", None, None, None, slot.clone())?;
        Ok(())
    })?;
    let carried = match &slot {
        Some(p) => format!("its checkpoints, notes and its slot ({p})"),
        None => "its checkpoints and notes".into(),
    };
    let c = format!(
        "{tr} moves to a new terminal of its own and starts there from its handoff, with {carried}. This terminal is on no task now: \
         leave {tr}'s work to that terminal and carry on with the owner's other asks here."
    );
    Ok(ok(Some(&t), Some(c)))
}

/// `tb line`: this terminal's line; with `drop`, a task out of it and back to the board.
fn on_line(r: &mut Report) -> Result<Value> {
    let app = r.app;
    r.touch_session(true)?;
    let Some(sid) = r.sid.clone() else { return err(400, "tb line only works inside a Midna terminal.") };
    if body_has(&r.body, "drop") {
        let t = board::get_task(app, need_ref(&r.body["drop"], "task")?)?;
        let tr = rf("task", t.id());
        if t.s("line_session") != Some(sid.as_str()) {
            return err(409, format!("{tr} isn't in this terminal's line."));
        }
        lines::drop(app, &t, &r.name(), &format!("Taken out of {}'s line; waits for Start", r.name()))?;
        return Ok(with(ok(None, Some(format!("{tr} is back on the board; it waits for Start."))), json!({"line": lines::entries(app, &sid)?})));
    }
    let mut parts = vec![];
    if let Some(t) = board::task_for_session(app, Some(&sid))? {
        parts.push(format!("On {} “{}”.", rf("task", t.id()), t.st("title")));
    }
    let s = lines::summary(app, &sid)?;
    parts.push(if s.is_empty() { "Nothing waits in this terminal's line.".into() } else { s });
    Ok(with(ok(None, Some(parts.join(" "))), json!({"line": lines::entries(app, &sid)?})))
}

fn project_for(r: &Report, given: &str) -> Result<Option<String>> {
    if !given.trim().is_empty() {
        return Ok(Some(given.trim().to_string()));
    }
    let s = board::get_session(r.app, r.sid())?;
    Ok(s.and_then(|s| s.s("project").map(|x| x.to_string())).or_else(|| r.cwd.as_deref().and_then(base_name)))
}

/// The Midna project this terminal works in, from its folder: None when Midna has no project there.
fn here_project(r: &Report, sid: &str) -> Result<Option<String>> {
    let s = board::get_session(r.app, Some(sid))?;
    let dirs = [r.cwd.as_deref(), s.as_ref().and_then(|s| s.s("project_path"))];
    for d in dirs.into_iter().flatten() {
        if let Some(p) = projects::midna_project_at(r.app, Some(d))? {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

static PLANNED_WITH_FILES: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)^(.*)::\s*(\d*)\s*::\s*([#Tt0-9,\s]*)::([^:]*)$").unwrap());
static PLANNED_WITH_REFS: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)^(.*)::\s*(\d*)\s*::\s*([#Tt0-9,\s]*)$").unwrap());
static PLANNED_WITH_WAVE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)^(.*)::\s*(\d+)\s*$").unwrap());
static EARLIER_REF: Lazy<Regex> = Lazy::new(|| Regex::new(r"^#(\d+)$").unwrap());
static PLANNED_PART: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)^(.*)::\s*(model|effort|project|lane|pr|est)\s*=\s*([^:\s]*)\s*$").unwrap());

/// The project a planned task goes in: the one it names, in the board's spelling, or its goal's.
fn planned_in(r: &Report, g: &Row, named: &Value) -> Result<Value> {
    match named.as_str().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) if Some(p) != g.s("project") => Ok(json!(crate::reproject::name(r.app, &json!(p))?)),
        _ => Ok(g.v("project")),
    }
}

/// A `--task` item's named parts at the very end ("::model=small", "::effort=high", "::project=api",
/// "::lane=slot", "::pr=no", in any order), taken off before the rest is read: the rest, then the model, effort, project and lane.
fn planned_parts(item: &str) -> (String, Value, Value, Value, Value, Value, Value) {
    let (mut rest, mut parts) = (item.to_string(), [Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null]);
    while let Some(c) = PLANNED_PART.captures(&rest).filter(|c| !c[1].trim().is_empty()) {
        let k = ["model", "effort", "project", "lane", "pr", "est"].iter().position(|k| *k == &c[2]).unwrap_or(0);
        if parts[k].is_null() {
            parts[k] = json!(&c[3]);
        }
        rest = c[1].to_string();
    }
    let [model, effort, project, lane, pr, est] = parts;
    (rest, model, effort, project, lane, pr, est)
}

/// "title::detail", "title::detail::2" (its wave) or "title::detail::<wave or nothing>::T14 #1" (what it
/// waits for: a task, or the k-th task in the same command).
/// A `--task` item's files part ("::src/a.rs, src/b.rs" after the waits), the files the plan gives it.
fn planned_files(item: &str) -> (String, Value) {
    let (title, detail) = item.split_once("::").unwrap_or((item, ""));
    match PLANNED_WITH_FILES.captures(detail) {
        Some(c) => {
            let files: Vec<&str> = c[4].split(',').map(str::trim).filter(|f| !f.is_empty()).collect();
            (format!("{title}::{}::{}::{}", &c[1], &c[2], &c[3]), if files.is_empty() { Value::Null } else { json!(files) })
        }
        None => (item.to_string(), Value::Null),
    }
}

/// The files a wave plans for a task (`files` on a planned item: a list, or a comma-separated string), kept in its
/// context as `plan_files` for its wave mates' handoffs.
fn clean_files(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let items: Vec<String> = match v {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
        _ => vec![],
    };
    for f in items {
        let f = one_line(f.trim(), 200);
        if !f.is_empty() && !out.contains(&f) && out.len() < 30 {
            out.push(f);
        }
    }
    out
}

fn split_planned(item: &str) -> (String, String, Value, Value) {
    let (title, detail) = item.split_once("::").unwrap_or((item, ""));
    if let Some(c) = PLANNED_WITH_REFS.captures(detail) {
        let wave = c[2].parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null);
        let waits: Vec<String> = c[3].replace(',', " ").split_whitespace().map(|x| x.to_string()).collect();
        return (title.into(), c[1].into(), wave, if waits.is_empty() { Value::Null } else { json!(waits) });
    }
    if let Some(c) = PLANNED_WITH_WAVE.captures(detail) {
        return (title.into(), c[1].into(), json!(c[2].parse::<i64>().unwrap_or(0)), Value::Null);
    }
    (title.into(), detail.into(), Value::Null, Value::Null)
}

/// `#k` in what a planned task waits for: the k-th task made earlier in the same command.
fn earlier_refs(value: &Value, created: &[String]) -> Result<Value> {
    let items: Vec<String> = match value {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a.iter().map(|v| v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string())).collect(),
        Value::String(s) => s.replace(',', " ").split_whitespace().map(|x| x.to_string()).collect(),
        v => vec![v.to_string()],
    };
    let mut out = vec![];
    for v in items {
        match EARLIER_REF.captures(v.trim()) {
            Some(c) => {
                let k: usize = c[1].parse().unwrap_or(0);
                if k < 1 || k > created.len() {
                    return err(400, format!("#{k} has to point at a task listed before it in the same command; #1 is the first."));
                }
                out.push(json!(created[k - 1]));
            }
            None => out.push(json!(v)),
        }
    }
    Ok(json!(out))
}

/// Adds `items` to goal `g` with `status`: planned, or queued when they join a goal that's running.
fn planned(r: &Report, g: &Row, items: &Value, status: &str, warnings: &mut Vec<String>) -> Result<Vec<String>> {
    let log = if status == "planned" { format!("Planned by {}", r.name()) } else { format!("Added by {} and queued: {} is running", r.name(), rf("goal", g.id())) };
    let mut created: Vec<String> = vec![];
    let waves_before = crate::pace::waves_left(r.app, g)?;
    let items = items.as_array().cloned().unwrap_or_default();
    estimate::need_items(r.app, &unestimated(&items)?)?;
    crate::trials::refuse_plan(r.app, &trial_items(&items)?)?;
    for item in items {
        let (item, files, model, effort, project, lane, pr, est) = match &item {
            Value::String(s) => {
                let (s, model, effort, project, lane, pr, est) = planned_parts(s);
                let (rest, files) = planned_files(&s);
                (Value::String(rest), files, model, effort, project, lane, pr, est)
            }
            v => (v.clone(), v.get("files").cloned().unwrap_or(Value::Null), v.get("model").cloned().unwrap_or(Value::Null),
                  v.get("effort").cloned().unwrap_or(Value::Null), v.get("project").cloned().unwrap_or(Value::Null),
                  v.get("lane").cloned().unwrap_or(Value::Null), v.get("ships_pr").cloned().unwrap_or(Value::Null),
                  v.get("est").cloned().unwrap_or(Value::Null)),
        };
        let project = planned_in(r, g, &project)?;
        let (title, detail, wave, waits) = match &item {
            Value::String(s) => split_planned(s),
            Value::Object(o) => (
                o.s("title").unwrap_or("").to_string(),
                o.s("detail").unwrap_or("").to_string(),
                o.get("wave").cloned().unwrap_or(Value::Null),
                o.get("waits_for").cloned().unwrap_or(Value::Null),
            ),
            _ => continue,
        };
        let title = one_line(&title, 300);
        if title.is_empty() {
            continue;
        }
        let c = ops::new_task(
            r.app,
            &json!({"title": title, "detail": detail.trim(), "project": project, "goal_id": g.id(),
                    "status": status, "pickup": {"mode": "queue"}, "also": item.get("also"), "wave": wave,
                    "waits_for": earlier_refs(&waits, &created)?, "locks": item.get("locks"), "alone": item.get("alone"), "lane": lane, "pr_base": item.get("pr_base"),
                    "jira": item.get("jira"), "ticket_summary": item.get("ticket_summary"), "ticket_text": item.get("ticket_text"),
                    "stack_on": item.get("stack_on"), "same_pr": item.get("same_pr"), "stack_merge": item.get("stack_merge"), "ships_pr": if pr.is_null() { item.get("ships_pr").cloned().unwrap_or(Value::Null) } else { pr },
                    "devices": item.get("devices"), "bits": item.get("bits"), "area": item.get("area"), "model": model, "effort": effort,
                    "from_issue_id": item.get("from_issue_id"), "latest": item.get("latest"), "kind": item.get("kind"), "est": est,
                    "not_backlog": item.get("not_backlog").filter(|v| !v.is_null()).or(r.body.get("not_backlog")),
                    "origin": item.get("origin").filter(|o| !o.is_null()).cloned()
                        .unwrap_or_else(|| json!({"from": format!("Planned in {}", rf("goal", g.id())), "by": r.name()}))}),
            &r.name(),
            Some(&log),
        )?;
        created.push(c["ref"].as_str().unwrap_or("").to_string());
        let files = clean_files(Some(&files));
        if let (false, Some(tid)) = (files.is_empty(), c["id"].as_i64()) {
            let mut ctx = board::task_context(&board::get_task(r.app, tid)?);
            ctx.insert("plan_files".into(), json!(files));
            board::save_context(r.app, tid, &ctx, false)?;
        }
        for w in c["warnings"].as_array().cloned().unwrap_or_default() {
            if let Some(w) = w.as_str().map(|w| w.to_string()) {
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
        }
    }
    if !created.is_empty() {
        let g = board::get_goal(r.app, g.id())?;
        let plan = [crate::worklane::plan_warnings(r.app, &g)?, crate::stack::plan_warnings(r.app, &g)?, crate::planning::tiny_prs_warnings(r.app, &g)?, crate::planning::release_warnings(r.app, &g)?,
                    crate::pace::plan_warnings(r.app, &g, Some(waves_before))?, crate::devices::plan_warnings(r.app, &g)?];
        for w in plan.into_iter().flatten() {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
    }
    Ok(created)
}

/// Each `--task` item's title, detail and whether it's a human task, for the plan check's trial-run refusal.
fn trial_items(items: &[Value]) -> Result<Vec<(String, String, bool)>> {
    let mut out = vec![];
    for item in items {
        let (title, detail, kind) = match item {
            Value::String(s) => {
                let (rest, ..) = planned_parts(s);
                let (title, detail, ..) = split_planned(&planned_files(&rest).0);
                (title, detail, Value::Null)
            }
            Value::Object(o) => (o.s("title").unwrap_or("").to_string(), o.s("detail").unwrap_or("").to_string(), item.get("kind").cloned().unwrap_or(Value::Null)),
            _ => continue,
        };
        let title = one_line(&title, 300);
        if !title.is_empty() {
            out.push((title, detail, crate::design::clean_kind(Some(&kind))? == Some(crate::human::KIND)));
        }
    }
    Ok(out)
}

/// The titles of `--task` items for agent work that give no estimate, or one that isn't a length.
fn unestimated(items: &[Value]) -> Result<Vec<String>> {
    let mut out = vec![];
    for item in items {
        let (title, est, kind) = match item {
            Value::String(s) => {
                let (rest, _, _, _, _, _, est) = planned_parts(s);
                (split_planned(&rest).0, est, Value::Null)
            }
            Value::Object(o) => (o.s("title").unwrap_or("").to_string(), item.get("est").cloned().unwrap_or(Value::Null), item.get("kind").cloned().unwrap_or(Value::Null)),
            _ => continue,
        };
        let title = one_line(&title, 300);
        if title.is_empty() || crate::design::clean_kind(Some(&kind))? == Some(crate::human::KIND) {
            continue;
        }
        if estimate::parse(Some(&est))?.is_none() {
            out.push(title);
        }
    }
    Ok(out)
}

fn on_propose(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let g = board::get_goal(r.app, need_ref(&r.body["goal"], "goal")?)?;
    let tasks = r.body.get("tasks").cloned().unwrap_or(json!([]));
    let mut warnings = vec![];
    let (status, why) = board::joining_status(r.app, g.id(), as_bool(r.body.get("planned"), false))?;
    let created = planned(r, &g, &tasks, status, &mut warnings)?;
    if created.is_empty() {
        return err(400, "Name at least one task with a title: --task \"title::what to do\".");
    }
    note_made(r, &created)?;
    // A running goal is reviewed again by the board's tick, once enough has joined and it's quiet.
    if !board::goal_running(r.app, g.id())? {
        crate::plan_review::queue(r.app, g.id(), "the plan changed", &r.name());
    }
    Ok(with(ok(None, None), json!({"created": created, "goal": rf("goal", g.id()), "project": g.v("project"), "status": status, "why": why, "warnings": warnings})))
}

fn on_goal(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let project = project_for(r, &r.b("project"))?;
    let est = estimate::need_goal(r.app, &r.body)?;
    let g = ops::new_goal(
        r.app,
        &json!({"name": r.body.get("name"), "outcome": r.b("outcome"), "tldr": r.b("tldr"), "project": project, "product": r.body.get("product"),
                "after": r.body.get("after"), "area": r.body.get("area"), "pr_base": r.body.get("pr_base"), "est": est}),
    )?;
    let gid = g["id"].as_i64().unwrap_or(0);
    let tasks = r.body.get("tasks").cloned().unwrap_or(json!([]));
    let mut warnings = vec![];
    // This conversation made the goal and its tasks: "run the goal" and "run it" here can mean it.
    if let Some(sid) = r.sid() {
        crate::startword::note_made_goal(r.app, sid, gid)?;
    }
    let created = planned(r, &board::get_goal(r.app, gid)?, &tasks, "planned", &mut warnings)?;
    note_made(r, &created)?;
    if !created.is_empty() {
        crate::plan_review::queue(r.app, gid, "new plan", &r.name());
    }
    Ok(with(ok(None, None), json!({"goal": g["ref"], "name": g["name"], "project": g["project"], "created": created, "warnings": warnings})))
}

fn on_new_task(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let issues = named_issues(r)?;
    let issue = issues.first().cloned();
    let more: Vec<i64> = issues.iter().skip(1).map(|b| b.id()).collect();
    let mut title = one_line(&r.b("title"), 300);
    if let (true, Some(b)) = (title.is_empty(), &issue) {
        title = one_line(&b.st("title"), 300);
    }
    if title.is_empty() {
        return err(400, "A task needs a title.");
    }
    if let Some(why) = r.screened.as_ref().and_then(|s| screen::human_refusal(r.app, s)) {
        return err(409, why);
    }
    if crate::design::clean_kind(r.body.get("kind"))? != Some(crate::human::KIND) {
        estimate::need_task(r.app, &r.body)?;
        crate::trials::refuse(r.app, false, &title, &r.b("detail"))?;
    }
    if as_bool(r.body.get("here"), false) {
        if crate::design::clean_kind(r.body.get("kind"))? == Some(crate::human::KIND) {
            return err(400, "A human task isn't done in a terminal; leave out --here.");
        }
        return new_task_here(r, &title, issue.as_ref(), &more);
    }
    if body_has(&r.body, "goal") {
        let g = board::get_goal(r.app, need_ref(&r.body["goal"], "goal")?)?;
        let in_project = planned_in(r, &g, &r.body["project"])?;
        if let Some(b) = issue.as_ref().filter(|b| b.v("project") != in_project) {
            return err(400, format!("{} is in {}, not {}; add --project {} to make its task there.", rf("issue", b.id()), b.st("project"),
                                    in_project.as_str().unwrap_or(""), b.st("project")));
        }
        let mut item = json!([{"title": title, "detail": r.b("detail"), "project": in_project, "also": r.body.get("also"), "wave": r.body.get("wave"),
                           "waits_for": r.body.get("waits_for"), "locks": r.body.get("locks"), "alone": r.body.get("alone"), "lane": r.body.get("lane"), "pr_base": r.body.get("pr_base"),
                           "jira": r.body.get("jira"), "files": r.body.get("files"),
                           "ticket_summary": r.body.get("ticket_summary"), "ticket_text": r.body.get("ticket_text"),
                           "stack_on": r.body.get("stack_on"), "same_pr": r.body.get("same_pr"), "stack_merge": r.body.get("stack_merge"), "ships_pr": r.body.get("ships_pr"),
                           "devices": r.body.get("devices"), "bits": r.body.get("bits"), "area": r.body.get("area"),
                           "not_backlog": r.body.get("not_backlog"), "kind": r.body.get("kind"), "est": r.body.get("est")}]);
        if let Some(b) = &issue {
            item[0] = with_issue(r, b, item[0].take());
        }
        let mut warnings = vec![];
        let (status, why) = board::joining_status(r.app, g.id(), as_bool(r.body.get("planned"), false))?;
        let created = planned(r, &g, &item, status, &mut warnings)?;
        if let (Some(b), Some(t)) = (&issue, created.first()) {
            let text = format!("Made into {t}, a {status} task in {}. Its handoff starts with this report and snapshot.", rf("goal", g.id()));
            crate::api::issue_tasked(r.app, b.id(), ref_id(t), &r.name(), &text)?;
            crate::api::link_issues(r.app, &board::get_task(r.app, ref_id(t))?, &more, &r.name())?;
        }
        note_made(r, &created)?;
        let wait_line = made_wait_line(r, &created)?;
        return Ok(with(ok(None, None), json!({"created": created, "title": title, "goal": rf("goal", g.id()), "project": in_project, "status": status, "why": why, "warnings": warnings,
                                              "wait_line": wait_line})));
    }
    if r.body.get("also").map(|a| !a.is_null() && a != &json!([])).unwrap_or(false) {
        return err(400, "Only a task in a goal can also finish other goals. Give it its home goal with --goal G<n>.");
    }
    let project = project_for(r, &r.b("project"))?;
    let planned_flag = as_bool(r.body.get("planned"), false);
    // A human task needs no Start: it goes to the owner once nothing holds it back.
    let human = crate::design::clean_kind(r.body.get("kind"))? == Some(crate::human::KIND);
    let mut fields = json!({"title": title, "detail": r.b("detail"), "project": project, "pickup": {"mode": if human { "queue" } else { "manual" }},
                "kind": r.body.get("kind"),
                "status": if planned_flag { "planned" } else { "queued" },
                "waits_for": r.body.get("waits_for"), "locks": r.body.get("locks"), "alone": r.body.get("alone"), "lane": r.body.get("lane"), "pr_base": r.body.get("pr_base"),
                "jira": r.body.get("jira"), "ticket_summary": r.body.get("ticket_summary"), "ticket_text": r.body.get("ticket_text"),
                "stack_on": r.body.get("stack_on"), "same_pr": r.body.get("same_pr"), "stack_merge": r.body.get("stack_merge"), "ships_pr": r.body.get("ships_pr"),
                "devices": r.body.get("devices"), "bits": r.body.get("bits"), "area": r.body.get("area"), "est": r.body.get("est"),
                "not_backlog": r.body.get("not_backlog"), "origin": {"from": "Added by an agent", "by": r.name()}});
    if let Some(b) = &issue {
        fields = with_issue(r, b, fields);
    }
    let log = if human { format!("Added by {} for you to do", r.name()) } else { format!("Added by {}; waits for you to press Start", r.name()) };
    let c = ops::new_task(r.app, &fields, &r.name(), Some(&log))?;
    if let Some(b) = &issue {
        let text = format!("Made into {}, a queued task. Its handoff starts with this report and snapshot.", c["ref"].as_str().unwrap_or(""));
        crate::api::issue_tasked(r.app, b.id(), c["id"].as_i64().unwrap_or(0), &r.name(), &text)?;
        crate::api::link_issues(r.app, &board::get_task(r.app, c["id"].as_i64().unwrap_or(0))?, &more, &r.name())?;
    }
    let made = [c["ref"].as_str().unwrap_or("").to_string()];
    note_made(r, &made)?;
    let wait_line = made_wait_line(r, &made)?;
    Ok(with(ok(None, None), json!({"created": [c["ref"]], "title": title, "status": c["status"], "project": c["project"],
                                   "warnings": c.get("warnings").cloned().unwrap_or(json!([])), "wait_line": wait_line})))
}

/// The `tb wait-for` line for this terminal's task when the tasks it just made name it (`waitsfor::caller_needs_line`).
fn made_wait_line(r: &Report, refs: &[String]) -> Result<Option<String>> {
    let ids: Vec<i64> = refs.iter().map(|t| ref_id(t)).filter(|n| *n > 0).collect();
    waitsfor::caller_needs_line(r.app, r.sid(), &ids)
}

/// `--issue B<n>` (repeated): the backlog issues the new task fixes. The first is the one it's made from; the
/// rest link to it too. Only open issues from one project can be; any other is refused before anything changes.
fn named_issues(r: &Report) -> Result<Vec<Row>> {
    let ids = crate::api::issue_ids(&r.body, "issue")?;
    let mut out: Vec<Row> = vec![];
    for id in ids {
        let b = board::get_issue(r.app, id)?;
        match out.first() {
            None => crate::api::need_open(&b)?,
            Some(first) => crate::api::need_linkable(&b, None, &first.st("project"))?,
        }
        out.push(b);
    }
    Ok(out)
}

/// A new task's fields filled from the backlog issue it's made from, the way `tb backlog task` makes one:
/// linked to the issue, in its project, with its detail and area unless the command gave its own.
fn with_issue(r: &Report, b: &Row, mut fields: Value) -> Value {
    let from = crate::api::issue_task_fields(r.app, b, &r.name());
    for k in ["detail", "area"] {
        if r.b(k).trim().is_empty() {
            fields[k] = from[k].clone();
        }
    }
    for k in ["project", "from_issue_id", "latest", "origin"] {
        fields[k] = from[k].clone();
    }
    fields
}

fn ref_id(r: &str) -> i64 {
    r.trim_start_matches(['T', 'H']).parse().unwrap_or(0)
}

/// Notes on this terminal that its conversation made these tasks, for `tb start` on an unnamed "queue it".
fn note_made(r: &Report, refs: &[String]) -> Result<()> {
    let Some(sid) = r.sid() else { return Ok(()) };
    for id in refs.iter().filter_map(|t| t.trim_start_matches(['T', 'H']).parse::<i64>().ok()) {
        crate::startword::note_made(r.app, sid, id)?;
    }
    Ok(())
}

/// `tb task new … --here`: a task for the work this terminal is already doing, claimed at once. With `goal` it
/// sits in that goal (design work whose build tasks follow there); held by this terminal, the goal's runner
/// never starts it elsewhere.
fn new_task_here(r: &mut Report, title: &str, issue: Option<&Row>, more: &[i64]) -> Result<Value> {
    let app = r.app;
    let Some(sid) = r.sid.clone() else { return err(400, "--here only works inside a Midna terminal.") };
    if r.body.get("also").map(|a| !a.is_null() && a != &json!([])).unwrap_or(false) {
        return err(400, "--here takes no --also: give the task its one goal with --goal G<n>.");
    }
    let goal = if body_has(&r.body, "goal") { Some(board::get_goal(app, need_ref(&r.body["goal"], "goal")?)?) } else { None };
    let place = r.b("line");
    let current = board::task_for_session(app, Some(&sid))?;
    if let Some(mine) = &current {
        let mr = rf("task", mine.id());
        if place.is_empty() {
            return err(
                409,
                format!(
                    "This terminal is already on {mr} “{}”; its work is tracked there. If this is separate work, add it to \
                     this terminal's line: --here --next (after {mr}), or --here --now (switch to it; {mr} waits here to resume).",
                    mine.st("title")
                ),
            );
        }
        if place == "now" {
            if let Some(why) = cant_switch(mine) {
                return err(409, why);
            }
            r.update_where(mine, false)?;
        }
    }
    let name = r.name();
    let owner = app.cfg.owner.clone();
    let Some(h) = here_project(r, &sid)? else {
        let dir = r.cwd.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| ".".into());
        return err(
            409,
            format!(
                "Midna has no project for this terminal's folder ({dir}), so the board can't track work here. \
                 Add it first: midna project add {dir}, then run this again."
            ),
        );
    };
    let given = r.b("project");
    let project = if given.trim().is_empty() { h.clone() } else { crate::reproject::name(app, &json!(given))? };
    if project != h {
        let p = &project;
        return err(
            409,
            format!(
                "This terminal works in {h}, so --here can't take {p}'s work: the task would be tracked here while its work \
                 happens in another repository. Make it a task in {p} instead: tb task new \"{title}\" --est <len> --project {p} (without --here)."
            ),
        );
    }
    let mut fields = json!({"title": title, "detail": r.b("detail").trim(), "project": project, "pickup": {"mode": "manual"},
            "jira": r.body.get("jira"), "ticket_summary": r.body.get("ticket_summary"), "ticket_text": r.body.get("ticket_text"),
            "stack_on": r.body.get("stack_on"), "same_pr": r.body.get("same_pr"), "stack_merge": r.body.get("stack_merge"), "ships_pr": r.body.get("ships_pr"),
            "area": r.body.get("area"), "not_backlog": r.body.get("not_backlog"), "goal_id": goal.as_ref().map(|g| g.id()),
            "kind": r.body.get("kind"), "waits_for": "none", "est": r.body.get("est"),
            "origin": {"from": format!("Code changed in {name} while {owner} worked there"), "by": board::OWNER}});
    let how = match issue {
        Some(b) => {
            fields = with_issue(r, b, fields);
            format!("Taken from the backlog ({}) by {name}", rf("issue", b.id()))
        }
        None => format!("Added by {name} for the code it changed with {owner}"),
    };
    let c = ops::new_task(app, &fields, &name, Some(&how))?;
    let t = board::get_task(app, c["id"].as_i64().unwrap_or(0))?;
    let goal_ref = goal.as_ref().map(|g| json!(rf("goal", g.id()))).unwrap_or(Value::Null);
    crate::startword::note_made(app, &sid, t.id())?;
    if let Some(b) = issue {
        let text = format!("Taken as {} on {name}. Its handoff starts with this report and snapshot.", rf("task", t.id()));
        crate::api::issue_tasked(app, b.id(), t.id(), &name, &text)?;
        crate::api::link_issues(app, &t, more, &name)?;
    }
    if let (Some(mine), "next") = (&current, place.as_str()) {
        lines::enqueue(app, &t, &sid, lines::Place::Back)?;
        board::log_event(app, t.id(), &name, "status", &format!("Queued in {name} after {}", rf("task", mine.id())))?;
        let (tr, mr) = (rf("task", t.id()), rf("task", mine.id()));
        let text = format!("{tr} is queued in this terminal after {mr}; it starts here once {mr} is done. Carry on with {mr}.");
        return Ok(with(ok(Some(mine), Some(text)), json!({"created": [tr], "title": title, "status": "queued", "project": c["project"], "goal": goal_ref})));
    }
    if let Err(why) = board::claim(app, &t, &sid, r.claude.as_deref(), None, "Tracked", false)? {
        return err(409, why);
    }
    let t = board::get_task(app, t.id())?;
    r.sent(&t)?;
    let tr = rf("task", t.id());
    let mut text = format!(
        "Task board: you're on {tr} now, and the board tracks this terminal's work on it. Keep working with {owner}; \
         follow the task-board skill's “When you're on a task”, and finish with tb submit when the work is."
    );
    if let Some(g) = &goal {
        let gr = rf("goal", g.id());
        text.push_str(&format!(" {tr} is in {gr}; the tasks that build on it go there too: tb task new \"<title>\" --goal {gr}."));
    }
    if crate::design::is(&t) {
        text.push_str(" It's a design task: it ends without a PR, once its design is attached: tb attach <canvas or mockup link> --kind design --title \"<what it shows>\", then tb submit.");
    }
    if crate::research::is(&t) {
        text.push_str(&format!(" {}", crate::research::HOW_IT_ENDS));
    }
    if let Some(mine) = &current {
        text.push_str(&format!(" {} waits here to resume once {tr} is done.", rf("task", mine.id())));
    }
    Ok(with(ok(Some(&t), Some(text)), json!({"created": [tr], "title": title, "status": "working", "project": c["project"], "goal": goal_ref})))
}

fn on_attach(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let (url, title, kind, summary) = (r.b("url"), r.b("title"), r.b("kind"), r.b("summary"));
    let copy = r.b("copy");
    if !copy.trim().is_empty() && board::page_text(&copy).is_empty() {
        return err(400, "The --copy file has no text in it.");
    }
    if body_has(&r.body, "goal") {
        let g = board::get_goal(r.app, need_ref(&r.body["goal"], "goal")?)?;
        let a = board::add_attachment(r.app, &r.name(), &url, &title, &kind, &summary, None, Some(g.id()))?;
        attach_copy(r, &a)?;
        return Ok(with(ok(None, None), json!({"attachment": a, "goal": rf("goal", g.id())})));
    }
    let Some(t) = r.task()? else {
        return err(400, "No task on this terminal. Name one with --task T<n>, or a goal with --goal G<n>.");
    };
    let a = board::add_attachment(r.app, &r.name(), &url, &title, &kind, &summary, Some(t.id()), None)?;
    attach_copy(r, &a)?;
    Ok(with(ok(Some(&t), None), json!({"attachment": a})))
}

/// `tb attach --copy`: keep the text the agent read from the link, for a link the board can't open.
/// Attaching it again without one keeps the copy it has.
fn attach_copy(r: &Report, a: &Value) -> Result<()> {
    match a["id"].as_i64() {
        Some(aid) => board::set_attachment_copy(r.app, aid, &r.b("copy")),
        None => Ok(()),
    }
}

/// `tb unattach`: remove the task's (or, with `goal`, the goal's) attachment whose link, path or
/// title is `url`; the newest one when several match.
fn on_unattach(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let what = r.b("url");
    let (col, owner, task, goal) = if body_has(&r.body, "goal") {
        let g = board::get_goal(r.app, need_ref(&r.body["goal"], "goal")?)?;
        ("goal_id", g.id(), None, Some(g))
    } else {
        let Some(t) = r.task()? else {
            return err(400, "No task on this terminal. Name one with --task T<n>, or a goal with --goal G<n>.");
        };
        ("task_id", t.id(), Some(t), None)
    };
    let sql = format!("SELECT * FROM attachments WHERE {col} = ? AND removed_at IS NULL AND (url = ? OR title = ?) ORDER BY id DESC");
    let Some(a) = r.app.db.q1(&sql, p![owner, what, what])? else {
        return err(404, "Nothing attached there has that link, path or title.");
    };
    r.app.db.x("UPDATE attachments SET removed_at = ? WHERE id = ?", p![now_iso(), a.id()])?;
    if let Some(t) = &task {
        board::log_event(r.app, t.id(), &r.name(), "note", &format!("Removed the attachment {}", a.st("title")))?;
    }
    let goal = goal.map(|g| json!(rf("goal", g.id()))).unwrap_or(Value::Null);
    Ok(with(ok(task.as_ref(), None), json!({"removed": a.st("title"), "goal": goal})))
}

fn on_hello(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    store_plugin(r)?;
    Ok(ok(None, None))
}

fn on_delivered(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    let ids = r.body.get("ids").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    deliver::delivered(r.app, r.sid(), &ids)?;
    Ok(ok(None, None))
}

fn on_status(r: &mut Report) -> Result<Value> {
    r.touch_session(true)?;
    // A PR visit runs on a finished task, which isn't the terminal's own (#798).
    let visit = prflow::visited_by(r.app, r.sid().unwrap_or(""))?;
    let Some(t) = r.task()?.or_else(|| visit.clone()) else { return Ok(ok(None, Some("No task on this terminal.".into()))) };
    let asked_on_visit = visit.is_some_and(|v| v.id() == t.id() && midna::pr_asked(&v));
    let label = if asked_on_visit {
        "Needs you".to_string()
    } else if t.b("failed") {
        "Failed".to_string()
    } else {
        match t.s("status") {
            Some("planned") => "Planned".into(),
            Some("queued") => "Queued".into(),
            Some("working") => "Working".into(),
            Some("needs") => "Needs you".into(),
            Some("done") => "Done".into(),
            other => other.unwrap_or("").to_string(),
        }
    };
    let g = board::find_goal(r.app, t.i("goal_id"))?;
    let mut line = format!("{} · {} · {label}", rf("task", t.id()), t.st("title"));
    if let Some(sid) = r.sid().filter(|s| t.s("session_id") == Some(*s)) {
        let s = lines::summary(r.app, sid)?;
        if !s.is_empty() {
            line = format!("{line}\n{s}");
        }
    }
    if let Some(note) = crate::review_triage::agent_note(r.app, &t)? {
        line = format!("{line}\n{note}");
    }
    Ok(with(
        ok(Some(&t), Some(line)),
        json!({"title": t.v("title"), "status": t.v("status"), "jira_key": t.v("jira_key"), "pr_url": t.v("pr_url"),
               "goal": g.map(|g| g.v("name")).unwrap_or(Value::Null)}),
    ))
}

const START_TEXT: &[(&str, &str)] =
    &[("startup", "Started a Claude session"), ("resume", "Resumed an earlier conversation"), ("clear", crate::startword::CLEARED)];

fn session_history(r: &Report, out: &Value) -> Option<(&'static str, String)> {
    let b = &r.body;
    match r.event.as_str() {
        "hook.session_start" => {
            let src = r.b("source");
            START_TEXT.iter().find(|(k, _)| *k == src).map(|(_, v)| ("start", v.to_string()))
        }
        "hook.prompt" => {
            let text = LEADING_MARKER_RE.replace(b["prompt"].as_str().unwrap_or(""), "").trim().to_string();
            // Tags are no one's prompt, but the start command's are the owner's word.
            if text.is_empty() || (text.starts_with('<') && crate::startword::start_command(&text).is_none()) {
                None
            } else {
                Some(("prompt", text))
            }
        }
        "hook.stop" => {
            let t = r.b("last_message");
            if t.is_empty() {
                None
            } else {
                Some(("reply", t))
            }
        }
        "hook.pre_compact" => Some((
            "compact",
            format!("Compacted its conversation{}", if r.b("trigger") == "manual" { " (you asked)" } else { "" }),
        )),
        "hook.commit" => {
            let cmd = r.b("command");
            if cmd.contains("git push") {
                Some(("commit", format!("Pushed {}", r.git.s("branch").filter(|s| !s.is_empty()).unwrap_or("the branch"))))
            } else {
                Some(("commit", format!("Committed: {}", commit_subject(r, &r.b("output")))))
            }
        }
        "hook.api_error" => Some(("wait", api_error_of(r).1)),
        "hook.attention" => {
            if r.waiting_on_background {
                return None;
            }
            let what = match r.b("notification_type").as_str() {
                "permission_prompt" => "Waiting for permission",
                "idle_prompt" => "Waiting for your reply",
                _ => "Waiting for you",
            };
            let msg = r.b("message");
            Some(("wait", if msg.is_empty() { what.to_string() } else { format!("{what}: {msg}") }))
        }
        "hook.session_end" => {
            let reason = r.b("reason");
            Some((
                "end",
                format!("The Claude session ended{}", if reason.is_empty() || reason == "other" { String::new() } else { format!(" ({reason})") }),
            ))
        }
        "tb.found" => Some(("found", format!("Reported an issue: {}", r.b("title")))),
        "tb.checkpoint" => {
            let done = str_list(b.get("done"));
            Some((
                "checkpoint",
                format!("Checkpoint saved{}", if done.is_empty() { String::new() } else { format!(": {}", done.iter().take(2).cloned().collect::<Vec<_>>().join("; ")) }),
            ))
        }
        "tb.question" => {
            if let Some(a) = out.get("source").and_then(|s| s.as_str()) {
                Some(("ask", format!("Asked, and the board answered it from {a}: {}", r.b("text"))))
            } else {
                Some(("ask", format!("Asked you: {}", out.get("question").and_then(|q| q.as_str()).map(|s| s.to_string()).unwrap_or_else(|| r.b("text")))))
            }
        }
        "tb.withdraw" => Some(("ask", format!("Withdrew its question: {}", r.b("why")))),
        "tb.done" => Some(("done", format!("Finished {}: {}", out["task"].as_str().unwrap_or("its task"), r.b("summary")))),
        "tb.step" if out["passed"] == false => out["step"].as_str().map(|s| ("step", format!("The step {s} didn't pass"))),
        "tb.step" if as_bool(r.body.get("skip"), false) => {
            out["step"].as_str().map(|s| ("step", format!("Skipped the step {s}: {}", r.b("why"))))
        }
        "tb.step" => out["step"].as_str().map(|s| ("step", format!("Did the step {s}"))),
        "tb.step_ask" => out["step"].as_str().map(|s| ("ask", format!("Asked you to do the step {s}"))),
        "tb.step_fail" => out["step"].as_str().map(|s| match out.get("source").and_then(|a| a.as_str()) {
            Some(a) => ("ask", format!("The step {s} can't pass, and the board answered it from {a}: {}", r.b("why"))),
            None => ("ask", format!("The step {s} can't pass: {}", r.b("why"))),
        }),
        "tb.fail" => Some(("fail", format!("Gave up on {}: {}", out["task"].as_str().unwrap_or("its task"), r.b("reason")))),
        "tb.take" => out["task"].as_str().map(|t| ("take", format!("Picked up {t}"))),
        "tb.switch" => out["task"].as_str().map(|t| ("take", format!("Switched to {t}"))),
        "tb.move" => out["task"].as_str().map(|t| ("take", format!("Moved {t} to a terminal of its own"))),
        _ => None,
    }
}

type Handler = fn(&mut Report) -> Result<Value>;

fn handler(event: &str) -> Option<Handler> {
    Some(match event {
        "hook.session_start" => on_session_start,
        "hook.prompt" => on_prompt,
        "hook.stop" => on_stop,
        "hook.pre_compact" => on_pre_compact,
        "hook.commit" => on_commit,
        "hook.tool_start" => on_tool_start,
        "hook.tool_end" => on_tool_end,
        "hook.session_end" => on_session_end,
        "hook.attention" => on_attention,
        "hook.ask" => on_ask,
        "hook.ask_done" => on_ask_done,
        "hook.api_error" => on_api_error,
        "hook.delivered" => on_delivered,
        "tb.note" => on_note,
        "tb.checkpoint" => on_checkpoint,
        "tb.estimate" => on_estimate,
        "tb.found" => on_found,
        "tb.question" => on_question,
        "tb.withdraw" => on_withdraw,
        "tb.wait_for" => on_wait_for,
        "tb.wait_until" => on_wait_until,
        "tb.done" => on_done,
        "tb.fail" => on_fail,
        "tb.step" => on_step,
        "tb.step_ask" => on_step_ask,
        "tb.step_fail" => on_step_fail,
        "tb.step_triage" => on_step_triage,
        "tb.step_aim" => on_step_aim,
        "tb.step_publish" => on_step_publish,
        "tb.take" => on_take,
        "tb.propose" => on_propose,
        "tb.goal" => on_goal,
        "tb.attach" => on_attach,
        "tb.unattach" => on_unattach,
        "tb.new_task" => on_new_task,
        "tb.hello" => on_hello,
        "tb.status" => on_status,
        "tb.switch" => on_switch,
        "tb.line" => on_line,
        "tb.move" => on_move,
        _ => return None,
    })
}

const DEDUPE_FIELDS: &[&str] = &["text", "title", "summary", "reason", "prompt", "last_message", "message", "command", "task", "source", "done", "next", "ids"];
const DEDUPE_KEEP: usize = 4000;

fn dedupe_key(body: &Value) -> Option<String> {
    body.get("at").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
    let mut parts = vec![body.get("event").cloned(), body.get("session").cloned(), body.get("at").cloned()];
    parts.extend(DEDUPE_FIELDS.iter().map(|f| body.get(*f).cloned()));
    let mut h = DefaultHasher::new();
    serde_json::to_string(&parts).unwrap_or_default().hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

fn seen_before(app: &App, body: &Value, spooled: bool) -> bool {
    let Some(key) = dedupe_key(body) else { return false };
    let mut s = app.shared.lock();
    if s.recent_set.contains(&key) {
        return spooled;
    }
    s.recent_set.insert(key.clone());
    s.recent_reports.push_back(key);
    while s.recent_reports.len() > DEDUPE_KEEP {
        if let Some(old) = s.recent_reports.pop_front() {
            s.recent_set.remove(&old);
        }
    }
    false
}

/// Takes one report. A refused `tb submit` leaves the terminal's tab alone: the agent fixes what
/// stopped it and hands in again, so only a task that can't go on (`tb fail`) shows as failed.
pub fn handle(app: &App, body: Value, spooled: bool) -> Result<Value> {
    if !body.is_object() {
        return err(400, "A report must be a JSON object.");
    }
    if seen_before(app, &body, spooled) {
        app.info(format!("spool: skipped a report already received ({})", body["event"]));
        return Ok(json!({"ok": true, "task": null, "duplicate": true}));
    }
    let mut r = Report::new(app, body, spooled);
    let Some(f) = handler(&r.event) else {
        app.info(format!("report ignored: unknown event {:?}", r.event));
        return Ok(json!({"ok": true, "task": null, "ignored": true}));
    };
    if r.event == "hook.stop" || r.event == "hook.attention" {
        let path = r.body.get("transcript_path").and_then(|v| v.as_str()).map(|s| s.to_string());
        r.background = transcript::background_running(&app.cfg.claude_projects, path.as_deref()).unwrap_or_default();
    }
    if r.event == "hook.stop" && !spooled && !as_bool(r.body.get("stop_hook_active"), false) && r.task().ok().flatten().is_none() {
        if let Some(s) = board::get_session(app, r.sid()).ok().flatten() {
            let path = r.body.get("transcript_path").and_then(|v| v.as_str()).map(|s| s.to_string());
            let turn = transcript::last_turn(app, &s).or_else(|| transcript::last_turn_at(&app.cfg.claude_projects, path.as_deref()));
            if let Some(turn) = &turn {
                r.turn_files = turn.files.clone();
                r.turn_at = turn.at.as_str().map(|s| s.to_string());
            }
            let before = s.s("turn_tree").and_then(|t| serde_json::from_str::<Value>(t).ok());
            // Windows only from hooks that close them: once they have sent a call's end, or when this
            // turn's were opened by a hooks.json that sends one. A terminal still on hooks loaded
            // before the plugin stamped each call opens none for a subagent and closes none.
            let windows = s.s("turn_windows").and_then(|t| serde_json::from_str::<Value>(t).ok()).filter(|w| w.is_object() && (s.b("tool_ends") || w["ends"] == true));
            if let Some(mut windows) = windows {
                // The hook stamped each Bash and subagent call: only what changed while one ran is the
                // turn's. A call still open (its end lost, or run in the background) runs to the Stop,
                // unless it never ran: no result in the transcript, or one refused.
                let after = r.body.get("tree").cloned().unwrap_or(Value::Null);
                settle_windows(&mut windows, turn.as_ref(), before.as_ref(), &after);
                let none = transcript::Turn::default();
                let scope = turn_scope(&r.b("cwd"), after["root"].as_str().unwrap_or(""), turn.as_ref().unwrap_or(&none));
                let anywhere = windows["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str());
                let scoped = windows["shell_files"].as_array().into_iter().flatten().filter_map(|f| f.as_str()).filter(|f| scope.as_ref().is_none_or(|dirs| under_any(f, dirs)));
                for f in anywhere.chain(scoped) {
                    if !r.turn_files.iter().any(|x| x == f) {
                        r.turn_files.push(f.to_string());
                    }
                }
                r.turn_commit = windows["commit"].as_array().and_then(|c| Some((c.first()?.as_str()?.to_string(), c.get(1)?.as_str()?.to_string())));
            } else if let (Some(turn), Some(before), Some(after)) = (&turn, before, r.body.get("tree")) {
                // An older hook that doesn't stamp each call: the prompt's stamp, narrowed to the folders
                // the turn worked in.
                // The stamp only speaks for turns that could change files without naming them.
                if turn.ran_shell || turn.ran_subagent {
                    let (files, commit) = tree_changes(&before, after);
                    let scope = if turn.ran_subagent { None } else { turn_scope(&r.b("cwd"), after["root"].as_str().unwrap_or(""), turn) };
                    for f in files {
                        if !r.turn_files.contains(&f) && scope.as_ref().is_none_or(|dirs| under_any(&f, dirs)) {
                            r.turn_files.push(f);
                        }
                    }
                    r.turn_commit = commit;
                }
            }
        }
    }
    if r.event == "hook.stop" && !spooled && !as_bool(r.body.get("stop_hook_active"), false) {
        r.unshipped = r.task().ok().flatten().and_then(|t| unshipped(&r, &t));
    }
    if r.event == "hook.session_end" && !spooled && matches!(r.body["reason"].as_str(), None | Some("" | "other")) {
        // Midna is asked outside the transaction: it runs its CLI.
        r.exit_detail = r.sid.clone().and_then(|sid| crate::midna::exit_detail(app, &sid));
    }
    if r.event == "tb.question" && !spooled {
        r.asking = app.db.tx(|| hold_question(&r))?;
        let t = r.task().ok().flatten();
        let mut asked = one_line(&r.b("text"), 2000);
        let options = crate::ask::option_lines(r.body.get("options"));
        if !options.is_empty() {
            asked = format!("{asked}\n\nIts choices:\n{}", options.join("\n"));
        }
        let unscreened = t.is_none() && !app.cfg.questions.no_task && prflow::visited_by(app, r.sid().unwrap_or(""))?.is_none();
        if !unscreened {
            r.screened = screen::question(app, t.as_ref(), &asked);
        }
    }
    if r.event == "tb.step_fail" && !spooled {
        // Screened like a tb question: the owner's rules may already say what to do about this step (#1144).
        let why = one_line(&r.b("why"), 2000);
        if let (Some(t), false) = (r.task().ok().flatten(), why.is_empty()) {
            if let Some(step) = steps::find(app, &t, &r.b("name")).ok().filter(|s| step_fail_rule(&r, &t, s).is_none()) {
                r.screened = screen::question(app, Some(&t), &step_fail_screened(app, &step, &why));
            }
        }
    }
    if r.event == "tb.new_task" && !spooled && crate::design::clean_kind(r.body.get("kind")).ok().flatten() == Some(crate::human::KIND) {
        // Most human tasks an agent files are work an agent can do: screen it before it reaches the owner.
        let t = r.task().ok().flatten();
        r.screened = screen::human_task(app, t.as_ref(), r.sid(), &one_line(&r.b("title"), 300), &r.b("detail"));
        if let (Some(t), Some(why)) = (&t, r.screened.as_ref().and_then(|s| screen::human_refusal(app, s))) {
            let text = format!("The board refused a human task, “{}”: {why}", one_line(&r.b("title"), 300));
            app.db.tx(|| r.log(t.id(), "note", &text, None).map(|_| ()))?;
        }
    }
    if r.event == "tb.done" {
        let t = r.task().ok().flatten();
        done_refusals(&r, t.as_ref())?;
        if let (Some(t), false) = (&t, spooled) {
            // Its slot goes back once it's done: nothing may be left only there.
            if let Some(why) = crate::slots::release_refusal(app, t)? {
                return err(409, why);
            }
        }
        // With a reviewer set, the submit waits in code review and the board sends it on after.
        if let Some(t) = &t {
            if let Some(held) = crate::code_review::gate(app, &r.body, t, spooled)? {
                return Ok(held);
            }
        }
        crate::propen::before_done(app, &mut r.body, t.as_ref())?;
        finishing(&r)?;
    }
    if (r.event == "hook.commit" || r.event == "tb.done") && !spooled {
        // Re-infer the task's area from what its checkout changes, outside the transaction: it runs git.
        if let Some(t) = r.task().ok().flatten() {
            if let Err(e) = crate::areas::infer_task(app, t.id(), r.cwd.as_deref()) {
                app.info(format!("areas: couldn't infer {}'s area: {}", rf("task", t.id()), e.message));
            }
            if let Err(e) = commit_paths(&r, &t) {
                app.info(format!("lessons: couldn't record {}'s committed files: {}", rf("task", t.id()), e.message));
            }
        }
    }
    let gives_back = matches!(r.event.as_str(), "tb.done" | "tb.fail" | "tb.wait_for").then(|| r.task().ok().flatten()).flatten();
    let out = app.db.tx(|| {
        if API_RETRY_EVENTS.contains(&r.event.as_str()) {
            app.db.x("UPDATE sessions SET api_error = NULL, api_error_kind = NULL WHERE id = ?", p![r.sid()])?;
        }
        if API_BACK_EVENTS.contains(&r.event.as_str()) {
            app.db.x("UPDATE sessions SET api_error_at = NULL, api_error_tries = 0 WHERE id = ?", p![r.sid()])?;
        }
        if r.event.starts_with("hook.") && r.event != "hook.pre_compact" && r.event != "hook.delivered" {
            // Any other word from the terminal means its compaction is over; SessionStart "compact" ends it.
            app.db.x("UPDATE sessions SET compacting_at = NULL WHERE id = ? AND compacting_at IS NOT NULL", p![r.sid()])?;
        }
        let mut out = f(&mut r)?;
        if let Some(sid) = r.sid.clone() {
            if let Some((kind, text)) = session_history(&r, &out) {
                // Every board marker (a task's, a goal's planner, the ticket desk's) says the board sent it.
                let sent = r.event == "hook.prompt" && crate::startword::MARKER_RE.is_match(r.body["prompt"].as_str().unwrap_or(""));
                let kept = r.event == "hook.prompt" && r.b("prompt_cut") == crate::startword::KEPT_ENDS;
                let data = if sent { Some(crate::startword::BOARD_PROMPT) } else { kept.then_some(crate::startword::KEPT_ENDS) };
                // The end of the agent's message, which the hook sends apart from its start.
                let end = (r.event == "hook.stop" && kind == "reply").then(|| r.b("last_message_end")).filter(|e| !e.trim().is_empty());
                board::session_event_full(app, &sid, kind, &text, Some(&r.at), data, end.as_deref())?;
            }
            if r.event == "hook.prompt" {
                // Decide the start word as it's typed: what it grants `tb start`, and tell the agent.
                let prompt = r.body["prompt"].as_str().unwrap_or("");
                let owners = !crate::startword::MARKER_RE.is_match(prompt) && owners_ask(prompt);
                let research = if owners { crate::research::prompt_note(prompt, r.task()?.as_ref()) } else { None };
                let done = crate::doneword::note_prompt(app, &sid, owners)?;
                for c in crate::startword::note_prompt(app, &sid, owners)?.into_iter().chain(done).chain(research) {
                    out["context"] = match out["context"].as_str() {
                        Some(had) if !had.is_empty() => json!(format!("{had}\n\n{c}")),
                        _ => json!(c),
                    };
                }
            }
        }
        if r.event == "hook.prompt" {
            // A message Midna typed in counts as sent once the agent's prompt holds it, before `take`
            // could hand it over a second time.
            deliver::arrived(app, r.sid(), r.body["prompt"].as_str().unwrap_or(""))?;
        }
        if !spooled {
            let mut handed = deliver::take(app, r.sid(), &r.event)?;
            if handed.is_none() && r.stalled {
                handed = nudge(&r)?;
            }
            if let (None, Some(head)) = (&handed, r.unshipped.clone()) {
                handed = ship_nudge(&r, &head)?;
            }
            if let Some(h) = handed {
                out["deliver"] = h;
                if r.event == "hook.stop" {
                    r.set_session_status("working")?;
                    if let Some(t) = r.task()? {
                        crate::wait_until::resume(app, &t, board::BOARD, "Back from waiting: the board sent it something")?;
                    }
                }
            }
        }
        Ok(out)
    })?;
    let mut out = out;
    if !spooled && out["created"].is_array() && matches!(r.event.as_str(), "tb.new_task" | "tb.goal" | "tb.propose")
        && crate::design::clean_kind(r.body.get("kind")).ok().flatten() != Some(crate::human::KIND)
    {
        // How past estimates turned out, for the agent that just made new ones.
        out["estimates"] = json!(crate::accuracy::summary_for(app, out["project"].as_str()));
    }
    if let Some(t) = gives_back {
        give_back_slot(app, t.id());
    }
    if let Some(id) = out["waited"].as_i64() {
        give_back_slot(app, id);
    }
    if r.event == "tb.take" && out["ok"] == true && !spooled {
        if let Some(text) = r.task().ok().flatten().and_then(|t| reclaim_on_take(app, &t)) {
            out["context"] = match out["context"].as_str() {
                Some(had) if !had.is_empty() => json!(format!("{had}\n\n{text}")),
                _ => json!(text),
            };
        }
    }
    // After the slot given back, which the next task may take. The move is saved by now: a failure
    // here leaves the agent without its text, not the report refused.
    let later = r.line_later.borrow_mut().take();
    let text = later.and_then(|l| lines::finish(app, &l).unwrap_or_else(|e| {
        app.info(format!("lines: couldn't write the text that moves the terminal on after {}: {}", r.event, e.message));
        None
    }));
    if let Some(text) = text {
        out["context"] = match out["context"].as_str() {
            Some(had) if !had.is_empty() => json!(format!("{had}\n\n{text}")),
            _ => json!(text),
        };
    }
    Ok(out)
}

/// A task that's done, failed or parked gives its worktree slot back, unless something there isn't
/// pushed yet (the log says what). So does a PR visit that ends, so the next work can take the slot.
pub(crate) fn give_back_slot(app: &App, id: i64) {
    let Ok(t) = board::get_task(app, id) else { return };
    if t.s("status") != Some("done") && waitsfor::parked(&t).is_none() {
        return;
    }
    if let Err(e) = crate::slots::release_if_clean(app, &t) {
        app.info(format!("worktrees: {} couldn't give back its slot: {}", rf("task", id), e.message));
    }
}

/// A task taken in a terminal after it gave its worktree slot back (taken back for its PR, a parked
/// one carrying on) claims a slot again, outside the transaction since it runs git: the terminal's
/// folder may be the old slot, which the next task may hold by now (B411). What to tell the agent,
/// or None when it needs no slot or holds one already.
fn reclaim_on_take(app: &App, t: &Row) -> Option<String> {
    if t.s("status") == Some("done") || !crate::slots::needs_claim(app, t).unwrap_or(false) {
        return None;
    }
    let tr = rf("task", t.id());
    let left = format!("{tr} gave its worktree slot back earlier, so the folder this terminal is in may be another task's slot now: change nothing there.");
    let text = match crate::slots::reclaim(app, t) {
        Ok(Some(path)) => {
            let name = crate::slots::held(app, t).ok().flatten().map(|s| format!("slot-{}", s.i0("n"))).unwrap_or_else(|| "a slot".into());
            format!("{left} The board claimed it {name} again ({path}): cd {path} and work there from now on.")
        }
        Ok(None) => return None,
        Err(e) if e.message == crate::slots::WAIT => format!("{left} The pool is full: run tb slot claim, which waits for a slot and prints the folder to work in."),
        Err(e) => format!("{left} The board couldn't claim it a slot ({}): run tb slot claim and work in the folder it prints.", e.message),
    };
    Some(text)
}

/// The end a hook gives a spooled report while it sends it in the background (`tb hook Send`); the
/// spool reader leaves it alone until it's older than `SENDING_STALE`.
pub const SENDING: &str = ".sending";
/// How old a report being sent gets before the spool reader takes it as lost by its sender.
pub const SENDING_STALE: Duration = Duration::from_secs(120);

pub fn ingest_spool(app: &App) -> Result<usize> {
    let dir = app.cfg.spool_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(0) };
    let mut items = vec![];
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        let lost = name.ends_with(&format!(".json{SENDING}")) && e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > SENDING_STALE);
        if !(name.ends_with(".json") || lost) || name.starts_with('.') {
            continue;
        }
        match std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            Some(body) => items.push((body["at"].as_str().unwrap_or("").to_string(), name, p, body)),
            None => {
                app.info(format!("spool {name} unreadable; moved aside"));
                let _ = std::fs::rename(&p, p.with_extension("json.bad"));
            }
        }
    }
    items.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let mut done = 0;
    for (_, name, p, body) in items {
        match handle(app, body, true) {
            Ok(_) => done += 1,
            Err(e) => app.info(format!("spool {name} refused: {}", e.message)),
        }
        let _ = std::fs::remove_file(&p);
    }
    if done > 0 {
        app.info(format!("spool: handled {}", plural(done as i64, "report")));
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spool_reader_takes_a_report_being_sent_only_once_its_sender_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(crate::config::Config::for_tests(dir.path()));
        let spool = app.cfg.spool_dir();
        let body = json!({"event": "hook.tool_end", "session": "s1", "at": "2026-10-26T10:00:00Z"}).to_string();
        let plain = spool.join("0001-1-a.json");
        let sending = spool.join(format!("0002-1-b.json{SENDING}"));
        let lost = spool.join(format!("0003-1-c.json{SENDING}"));
        for p in [&plain, &sending, &lost] {
            std::fs::write(p, &body).unwrap();
        }
        let f = std::fs::OpenOptions::new().write(true).open(&lost).unwrap();
        f.set_modified(std::time::SystemTime::now() - SENDING_STALE - Duration::from_secs(5)).unwrap();
        ingest_spool(&app).unwrap();
        assert!(!plain.exists());
        assert!(sending.exists(), "its sender still has it");
        assert!(!lost.exists());
    }

    #[test]
    fn a_queued_report_is_answered_without_its_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(crate::config::Config::for_tests(dir.path()));
        let mut q = crate::api::Query::new();
        q.insert("queue".into(), "1".into());
        let ok = crate::api::dispatch(&app, "POST", "/report", &q, &json!({"event": "hook.tool_end", "session": "s1"})).unwrap();
        assert_eq!(ok, json!({"ok": true, "queued": true}));
        let refused = crate::api::dispatch(&app, "POST", "/report", &q, &json!({"event": 7})).unwrap();
        assert_eq!(refused["queued"], true, "a report the board refuses is only logged");
    }

    #[test]
    fn git_place_reads_dash_c_then_cd() {
        // The folder as this OS writes it: `\w\other` on Windows.
        let place = |cmd: &str, cwd: &str| git_place(cmd, cwd).map(|p| p.replace('\\', "/"));
        assert_eq!(place("git -C ../other commit -m x", "/w/proj").as_deref(), Some("/w/other"));
        assert_eq!(place("cd /srv/repo && git add . && git commit -m x", "/w/proj").as_deref(), Some("/srv/repo"));
        assert_eq!(place("cd a; cd ./b && git push", "/w").as_deref(), Some("/w/a/b"));
        assert_eq!(place("git commit -m x", "/w/proj"), None);
        assert_eq!(place("git -C ../other status", "/w/proj"), None);
    }

    #[test]
    fn agent_memory_notes_are_not_project_work() {
        assert!(memory_under("/Users/m/.claude/projects/-Users-m-proj/memory/note.md", "/Users/m"));
        assert!(memory_under("/Users/m/.claude/projects/-Users-m-proj/memory/MEMORY.md", "/Users/m"));
        assert!(!memory_under("/Users/m/.claude/projects/-Users-m-proj/settings.json", "/Users/m"));
        assert!(!memory_under("/Users/m/.claude/skills/x/SKILL.md", "/Users/m"));
        assert!(!memory_under("/Users/m/proj/memory/note.md", "/Users/m"));
    }

    #[test]
    fn resolve_unquotes_and_normalizes() {
        assert_eq!(resolve("/w/proj", "'../x/./y'").replace('\\', "/"), "/w/x/y");
        assert_eq!(resolve("/w/proj", "/abs").replace('\\', "/"), "/abs");
    }

    #[test]
    fn a_usage_limit_is_claude_codes_own_message() {
        assert!(LIMIT_RE.is_match("You've hit your session limit · resets 12:50pm (America/Phoenix)"));
        assert!(LIMIT_RE.is_match("You’ve hit your weekly limit"));
        assert!(LIMIT_RE.is_match("You've hit your limit · resets 3pm"));
        assert!(!LIMIT_RE.is_match("429 rate_limit_error"));
        assert!(!LIMIT_RE.is_match("The usage limit meter now holds its last value."));
    }
}
