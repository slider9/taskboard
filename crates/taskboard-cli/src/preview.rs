//! `tb preview <url>`: the card Midna shows when a taskboard:// link is hovered.
//!
//! Midna runs the command the app's Info.plist names (`MidnaLinkPreview`) with the URL and reads one
//! JSON object: {title, subtitle?, status?: {label, tone: ok|warn|err|busy|idle}, fields?: [[label,
//! value]] (≤6), lines?: [str] (≤4), progress?: {done, total}, open_label?, actions?: [item]}. A
//! non-zero exit (unknown ref, board down) makes Midna fall back to "Opens in Taskboard". It only reads.
//!
//! `actions` is the link menu for this ref as it stands now, in place of the static one the board
//! registers (`taskboardd::midna::link_menus`). Midna runs a `run` item only when its program is one
//! the registered menus use, so `tb focus` names this tb exactly as the board does.

use chrono::{DateTime, TimeZone};
use serde_json::{json, Value};

use crate::client::{self, CallError};

/// Midna gives the whole command 1.5s.
const BOARD_TIMEOUT: f64 = 1.0;
const MAX_LINES: usize = 4;
const LINE_MAX: usize = 160;

#[derive(Debug, PartialEq)]
pub enum Target {
    Task(i64),
    Goal(i64),
    Issue(i64),
}

/// The task, goal or backlog item a taskboard:// link names: taskboard://task/T6, taskboard://goal/G3,
/// taskboard://issue/B4, taskboard://#/?task=T6, taskboard://tasks#/goals/G5 (a bare number works
/// too). Any taskboard
/// scheme: Taskboard Dev's is taskboard-dev://.
pub fn parse_url(url: &str) -> Option<Target> {
    let (scheme, rest) = url.trim().split_once(':')?;
    if !scheme.to_ascii_lowercase().starts_with("taskboard") {
        return None;
    }
    let words: Vec<&str> = rest.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    words.windows(2).rev().find_map(|w| {
        let letter = match w[0].to_ascii_lowercase().as_str() {
            "task" | "tasks" => 't',
            "goal" | "goals" => 'g',
            "issue" | "issues" => 'b',
            _ => return None,
        };
        let digits = match w[1].strip_prefix(|c: char| c.is_ascii_alphabetic()) {
            Some(d) if w[1].starts_with([letter, letter.to_ascii_uppercase()]) => d,
            Some(_) => return None,
            None => w[1],
        };
        let n = digits.parse::<i64>().ok().filter(|n| *n > 0)?;
        Some(match letter {
            'g' => Target::Goal(n),
            'b' => Target::Issue(n),
            _ => Target::Task(n),
        })
    })
}

/// `port`: the board to ask when it isn't this machine's usual one (Taskboard Dev's).
pub fn run(url: &str, port: Option<u16>) -> Result<i32, String> {
    let target = parse_url(url).ok_or_else(|| format!("not a task, goal or backlog link: {url}"))?;
    let mut cfg = client::config();
    if let Some(p) = port {
        cfg.port = p;
    }
    let tb = std::env::current_exe().and_then(taskboardd::util::canonical).map(|p| p.display().to_string()).unwrap_or_else(|_| "tb".into());
    let path = match target {
        Target::Task(n) => format!("/tasks/T{n}"),
        Target::Goal(n) => format!("/goals/G{n}"),
        Target::Issue(n) => format!("/backlog/B{n}"),
    };
    let v = client::request(&cfg, "GET", &path, None, BOARD_TIMEOUT).map_err(|e| match e {
        CallError::Refused(m) | CallError::Unreachable(m) | CallError::TimedOut(m) => m,
    })?;
    let (mut card, actions) = match target {
        Target::Task(_) => (task_preview(&v, &chrono::Local::now()), task_actions(&v, url, &tb, cfg.port)),
        Target::Goal(_) => (goal_preview(&v), goal_actions(&v, url)),
        Target::Issue(_) => (issue_preview(&v), issue_actions(&v, url)),
    };
    card["actions"] = json!(actions);
    println!("{card}");
    Ok(0)
}

/// `tb focus T<n>`: brings the task's terminal to the front (a link menu's Go to its terminal).
pub fn focus(task: &str, port: Option<u16>) -> Result<i32, String> {
    let mut cfg = client::config();
    if let Some(p) = port {
        cfg.port = p;
    }
    client::request(&cfg, "POST", &format!("/tasks/{task}/focus"), Some(&json!({})), 5.0).map_err(|e| match e {
        CallError::Refused(m) | CallError::Unreachable(m) | CallError::TimedOut(m) => m,
    })?;
    Ok(0)
}

fn copy(r: &str) -> Value {
    json!({"label": format!("Copy {r}"), "copy": r})
}

/// The link's own scheme and board, for links to other pages: `taskboard-dev://task/T6` → `taskboard-dev://`.
fn scheme(url: &str) -> String {
    url.split_once("://").map(|(s, _)| format!("{s}://")).unwrap_or_else(|| "taskboard://".into())
}

/// Copy its ref; Go to its terminal while it has one; Open its PR once it has one; Start while
/// it could start on its own, Stop while it has a terminal, Mark done and Cancel task… while it's
/// open, all of which the app does (or confirms) as the owner.
pub fn task_actions(t: &Value, url: &str, tb: &str, port: u16) -> Vec<Value> {
    let r = s(t, "ref");
    let mut items = vec![copy(r)];
    let live = t["session"].is_object() && s(&t["session"], "status") != "gone";
    let pr = &t["pr"];
    if live || !s(pr, "url").is_empty() {
        items.push(json!({"divider": true}));
    }
    if live {
        items.push(json!({"label": "Go to its terminal", "run": [tb, "focus", r, "--port", port.to_string()]}));
    }
    if !s(pr, "url").is_empty() {
        let mut open = json!({"label": "Open its PR", "open": s(pr, "url")});
        if let Some(num) = pr["num"].as_i64().filter(|n| *n > 0) {
            open["detail"] = json!(format!("#{num}"));
        }
        items.push(open);
    }
    let page = format!("{}task/{r}", scheme(url));
    // Start and Stop as the app's Task menu offers them: a task in a goal starts with its goal.
    let status = s(t, "status");
    let retrying = !s(t, "start_retry_at").is_empty() && status == "queued";
    let start = matches!(status, "queued" | "planned") && !t["goal"].is_object() && t["starting"] != true && !retrying && !live;
    let open = status != "done" && t["failed"] != true;
    if start || live || open {
        items.push(json!({"divider": true}));
    }
    if start {
        items.push(json!({"label": "Start", "open": format!("{page}?do=start")}));
    }
    if live {
        // A busy terminal asks first in the app; an idle one closes at once.
        let act = if s(&t["session"], "status") == "idle" { "stop" } else { "stop-busy" };
        items.push(json!({"label": "Stop", "detail": "Closes its terminal", "open": format!("{page}?do={act}")}));
    }
    if open {
        items.push(json!({"label": "Mark done", "open": format!("{page}?do=done")}));
        items.push(json!({"label": "Cancel task…", "open": format!("{page}?do=cancel"), "style": "danger"}));
    }
    items
}

/// Copy its ref; Start, Pause or Resume as it stands; Open its backlog.
pub fn goal_actions(g: &Value, url: &str) -> Vec<Value> {
    let r = s(g, "ref");
    let mut items = vec![copy(r), json!({"divider": true})];
    if let Some((label, act)) = goal_run_action(g) {
        items.push(json!({"label": label, "open": format!("{}goal/{r}?do={act}", scheme(url))}));
    }
    items.push(json!({"label": "Open its backlog", "open": format!("{}#/goal/{r}?view=backlog", scheme(url))}));
    items
}

/// The goal's one run control: Resume while paused (`unpause` when it has planned tasks, which
/// only lifts the pause, as the app's Resume does), Pause while tasks run or wait their turn,
/// Start goal while it has planned tasks and nothing going. None once it's finished.
fn goal_run_action(g: &Value) -> Option<(&'static str, &'static str)> {
    let n = |key: &str| g[key].as_i64().unwrap_or(0);
    let tasks = g["tasks"].as_array().cloned().unwrap_or_default();
    let planned = tasks.iter().any(|t| s(t, "status") == "planned");
    let going = n("active") + n("queued") + n("starting") + n("needs") + n("review") + n("blocked") > 0;
    if g["paused"] == true {
        Some(("Resume goal", if planned { "unpause" } else { "resume" }))
    } else if going {
        Some(("Pause goal", "pause"))
    } else if planned {
        Some(("Start goal", "run"))
    } else {
        None
    }
}

/// Copy its ref; Open its task once it's one.
pub fn issue_actions(b: &Value, url: &str) -> Vec<Value> {
    let mut items = vec![copy(s(b, "ref"))];
    if let Some(t) = b["task_ref"].as_str().filter(|t| !t.is_empty()) {
        items.push(json!({"divider": true}));
        items.push(json!({"label": format!("Open {t}"), "open": format!("{}task/{t}", scheme(url))}));
    }
    items
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

fn status(label: &str, tone: &str) -> Value {
    json!({"label": label, "tone": tone})
}

fn clip(text: &str) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= LINE_MAX {
        return one;
    }
    format!("{}…", one.chars().take(LINE_MAX - 1).collect::<String>().trim_end())
}

fn task_status(t: &Value) -> Value {
    if t["failed"] == true {
        return status("Failed", "err");
    }
    match s(t, "status") {
        "done" if s(&t["pr"], "state") == "OPEN" => status("In review", "warn"),
        "done" => status("Done", "ok"),
        "needs" => status("Needs you", "warn"),
        "working" => status("Working", "busy"),
        "queued" if t["blocked"] == true => status("Blocked", "warn"),
        "queued" if !t["waiting"].is_null() => status("Waiting", "idle"),
        "queued" => status("Queued", "idle"),
        _ => status("Planned", "idle"),
    }
}

fn pr_field(pr: &Value) -> Option<String> {
    let num = pr["num"].as_i64()?;
    let state = match s(pr, "state") {
        "MERGED" => Some("merged"),
        "DECLINED" => Some("closed"),
        _ => match s(pr, "checks") {
            "pass" => Some("checks pass"),
            "fail" => Some("checks failing"),
            "pending" => Some("checks running"),
            _ => None,
        },
    };
    let repo = s(pr, "repo");
    let name = if repo.is_empty() { format!("#{num}") } else { format!("{repo}#{num}") };
    Some(match state {
        Some(st) => format!("{name} · {st}"),
        None => name,
    })
}

/// "2:05 PM" today, "Oct 3, 2:05 PM" another day.
pub fn clock<Tz: TimeZone>(at: &str, now: &DateTime<Tz>) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let at = DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&now.timezone());
    let time = at.format("%-I:%M %p").to_string();
    Some(if at.date_naive() == now.date_naive() { time } else { format!("{}, {time}", at.format("%b %-d")) })
}

pub fn task_preview<Tz: TimeZone>(t: &Value, now: &DateTime<Tz>) -> Value
where
    Tz::Offset: std::fmt::Display,
{
    let goal = &t["goal"];
    let subtitle = match goal["ref"].as_str() {
        Some(g) => format!("{g} · {} · {}", s(goal, "name"), s(t, "project")),
        None => s(t, "project").to_string(),
    };
    let mut fields: Vec<Value> = vec![];
    if let Some(name) = t["session"]["name"].as_str() {
        fields.push(json!(["Terminal", name]));
    }
    let branch = s(&t["context"]["where"], "branch");
    if !branch.is_empty() {
        fields.push(json!(["Branch", branch]));
    }
    if let Some(pr) = pr_field(&t["pr"]) {
        fields.push(json!(["PR", pr]));
    }
    if let Some(when) = t["updated_at"].as_str().and_then(|a| clock(a, now)) {
        fields.push(json!(["Updated", when]));
    }
    let ctx = &t["context"];
    let said = |key: &str, word: &str| -> Vec<String> {
        ctx[key].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(|x| clip(&format!("{word}: {x}"))).collect()
    };
    let mut lines = said("done", "Done");
    lines.truncate(MAX_LINES / 2);
    lines.extend(said("next", "Next"));
    if lines.is_empty() && !s(t, "latest").is_empty() {
        lines.push(clip(s(t, "latest")));
    }
    lines.truncate(MAX_LINES);
    json!({
        "title": format!("{} · {}", s(t, "ref"), s(t, "title")),
        "subtitle": subtitle,
        "status": task_status(t),
        "fields": fields,
        "lines": lines,
        "open_label": "Open task",
    })
}

fn goal_status(g: &Value) -> Value {
    let n = |key: &str| g[key].as_i64().unwrap_or(0);
    let (done, total) = (n("done"), n("total"));
    if n("active") > 0 {
        status(&format!("{} running", n("active")), "busy")
    } else if n("needs") > 0 {
        status("Needs you", "warn")
    } else if n("review") > 0 {
        status("In review", "busy")
    } else if total > 0 && done >= total && n("misses") > 0 {
        status("Outcome not met", "warn")
    } else if total > 0 && done >= total {
        status("Done", "ok")
    } else if n("blocked") > 0 {
        status("Blocked", "warn")
    } else if g["paused"] == true {
        status("Paused", "idle")
    } else if n("queued") > 0 || n("starting") > 0 {
        status("Queued", "idle")
    } else if n("failed") > 0 {
        // Failed tasks the goal moved past say so only once nothing else is live.
        status("Failed", "err")
    } else {
        status("Idle", "idle")
    }
}

pub fn goal_preview(g: &Value) -> Value {
    let (done, total) = (g["done"].as_i64().unwrap_or(0), g["total"].as_i64().unwrap_or(0));
    let running: Vec<String> = g["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| matches!(s(t, "status"), "working" | "needs") && t["failed"] != true)
        .map(|t| clip(&format!("{} · {}", s(t, "ref"), s(t, "title"))))
        .take(MAX_LINES)
        .collect();
    let mut fields = vec![json!(["Tasks", format!("{done} of {total} done")])];
    if let Some(prs) = g["prs_open"].as_array().filter(|p| !p.is_empty()) {
        fields.push(json!(["Open PRs", prs.len().to_string()]));
    }
    let mut card = json!({
        "title": format!("{} · {}", s(g, "ref"), s(g, "name")),
        "subtitle": s(g, "project"),
        "status": goal_status(g),
        "fields": fields,
        "lines": running,
        "open_label": "Open goal",
    });
    if total > 0 {
        card["progress"] = json!({"done": done.min(total), "total": total});
    }
    card
}

fn issue_status(b: &Value) -> Value {
    match s(b, "state") {
        "task" => status("Now a task", "ok"),
        "ticket" => status(b["jira_key"].as_str().unwrap_or("Ticket asked for"), "busy"),
        "drop" if s(b, "closed_as") == "fixed" => status("Fixed", "ok"),
        "drop" => status("Won’t do", "idle"),
        "defer" => status("Deferred", "idle"),
        "closed" => status("Closed", "ok"),
        _ => status("Open", "warn"),
    }
}

pub fn issue_preview(b: &Value) -> Value {
    let goal = &b["goal"];
    let subtitle = match goal["ref"].as_str() {
        Some(g) => format!("{g} · {} · {}", s(goal, "name"), s(b, "project")),
        None => s(b, "project").to_string(),
    };
    let mut fields: Vec<Value> = vec![];
    if !s(b, "kind_label").is_empty() {
        fields.push(json!(["Kind", s(b, "kind_label")]));
    }
    if let Some(t) = b["task_ref"].as_str() {
        fields.push(json!(["Task", t]));
    }
    if !s(b, "from").is_empty() {
        fields.push(json!(["From", s(b, "from")]));
    }
    let lines: Vec<String> = s(b, "detail").lines().map(str::trim).filter(|l| !l.is_empty()).map(clip).take(MAX_LINES).collect();
    json!({
        "title": format!("{} · {}", s(b, "ref"), s(b, "title")),
        "subtitle": subtitle,
        "status": issue_status(b),
        "fields": fields,
        "lines": lines,
        "open_label": "Open item",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn task_actions_follow_its_terminal_and_pr() {
        let none = json!({"ref": "T6", "status": "done", "session": null, "pr": null});
        assert_eq!(task_actions(&none, "taskboard://task/T6", "/Apps/tb", 7), vec![copy("T6")]);
        let gone = json!({"ref": "T6", "status": "done", "session": {"id": "s1", "status": "gone"}, "pr": null});
        assert_eq!(task_actions(&gone, "taskboard://task/T6", "/Apps/tb", 7), vec![copy("T6")]);
        let live = json!({"ref": "T6", "status": "done", "session": {"id": "s1", "status": "working"}, "pr": {"url": "https://github.com/o/r/pull/9", "num": 9, "state": "OPEN"}});
        assert_eq!(
            task_actions(&live, "taskboard://task/T6", "/Apps/tb", 7),
            vec![
                json!({"label": "Copy T6", "copy": "T6"}),
                json!({"divider": true}),
                json!({"label": "Go to its terminal", "run": ["/Apps/tb", "focus", "T6", "--port", "7"]}),
                json!({"label": "Open its PR", "open": "https://github.com/o/r/pull/9", "detail": "#9"}),
                json!({"divider": true}),
                json!({"label": "Stop", "detail": "Closes its terminal", "open": "taskboard://task/T6?do=stop-busy"}),
            ]
        );
    }

    #[test]
    fn a_task_starts_or_stops_from_its_link() {
        let queued = json!({"ref": "T6", "status": "queued", "failed": false, "session": null, "pr": null, "goal": null});
        let a = task_actions(&queued, "taskboard://task/T6", "/Apps/tb", 7);
        assert_eq!(a[2], json!({"label": "Start", "open": "taskboard://task/T6?do=start"}));
        assert_eq!(a[3]["label"], "Mark done");
        // A goal's task starts with its goal; one already starting or waiting to retry has no Start.
        for extra in [json!({"goal": {"ref": "G2"}}), json!({"starting": true}), json!({"start_retry_at": "2026-10-12T18:30:00Z"})] {
            let mut t = queued.clone();
            t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            assert!(task_actions(&t, "taskboard://task/T6", "/Apps/tb", 7).iter().all(|i| i["label"] != "Start"), "{extra}");
        }
        let idle = json!({"ref": "T6", "status": "working", "failed": false, "session": {"status": "idle"}, "pr": null});
        let a = task_actions(&idle, "taskboard-dev://task/T6", "/Apps/tb", 7);
        assert!(a.iter().all(|i| i["label"] != "Start"));
        assert_eq!(a[4]["open"], "taskboard-dev://task/T6?do=stop");
    }

    #[test]
    fn a_goal_starts_pauses_or_resumes_from_its_link() {
        let act = |g: Value| goal_actions(&g, "taskboard://goal/G5").iter().find(|i| i["open"].as_str().is_some_and(|o| o.contains("?do="))).cloned();
        let planned = json!([{"status": "planned"}]);
        assert_eq!(act(json!({"ref": "G5", "tasks": planned})), Some(json!({"label": "Start goal", "open": "taskboard://goal/G5?do=run"})));
        assert_eq!(act(json!({"ref": "G5", "active": 2})).unwrap()["label"], "Pause goal");
        assert_eq!(act(json!({"ref": "G5", "active": 2})).unwrap()["open"], "taskboard://goal/G5?do=pause");
        assert_eq!(act(json!({"ref": "G5", "queued": 1})).unwrap()["label"], "Pause goal");
        assert_eq!(act(json!({"ref": "G5", "paused": true, "queued": 1})).unwrap(), json!({"label": "Resume goal", "open": "taskboard://goal/G5?do=resume"}));
        assert_eq!(act(json!({"ref": "G5", "paused": true, "tasks": planned})).unwrap()["open"], "taskboard://goal/G5?do=unpause");
        assert_eq!(act(json!({"ref": "G5", "done": 3, "total": 3})), None, "a finished goal has nothing to run");
    }

    #[test]
    fn an_open_task_can_be_marked_done_or_cancelled_through_the_app() {
        let t = json!({"ref": "T6", "status": "working", "failed": false, "session": null, "pr": null});
        assert_eq!(
            task_actions(&t, "taskboard://#/?task=T6", "/Apps/tb", 7),
            vec![
                json!({"label": "Copy T6", "copy": "T6"}),
                json!({"divider": true}),
                json!({"label": "Mark done", "open": "taskboard://task/T6?do=done"}),
                json!({"label": "Cancel task…", "open": "taskboard://task/T6?do=cancel", "style": "danger"}),
            ]
        );
        let dev = task_actions(&json!({"ref": "T6", "status": "queued", "session": null, "pr": null}), "taskboard-dev://task/T6", "/Apps/tb", 7);
        assert_eq!(dev[3]["open"], "taskboard-dev://task/T6?do=done");
        assert_eq!(dev[4]["open"], "taskboard-dev://task/T6?do=cancel");
        let failed = json!({"ref": "T6", "status": "done", "failed": true, "session": null, "pr": null});
        assert_eq!(task_actions(&failed, "taskboard://task/T6", "/Apps/tb", 7), vec![copy("T6")]);
    }

    #[test]
    fn goal_and_issue_actions_keep_the_links_scheme() {
        let g = goal_actions(&json!({"ref": "G5"}), "taskboard-dev://goal/G5");
        assert_eq!(g[0], json!({"label": "Copy G5", "copy": "G5"}));
        assert_eq!(g[2]["open"], "taskboard-dev://#/goal/G5?view=backlog");
        assert_eq!(issue_actions(&json!({"ref": "B4", "task_ref": null}), "taskboard://issue/B4"), vec![copy("B4")]);
        let b = issue_actions(&json!({"ref": "B4", "task_ref": "T9"}), "taskboard://issue/B4");
        assert_eq!(b[2], json!({"label": "Open T9", "open": "taskboard://task/T9"}));
    }

    #[test]
    fn done_with_an_open_pr_is_in_review() {
        let t = json!({"status": "done", "pr": {"state": "OPEN"}});
        assert_eq!(task_status(&t)["label"], "In review");
        let t = json!({"status": "done", "pr": {"state": "MERGED"}});
        assert_eq!(task_status(&t)["label"], "Done");
    }

    #[test]
    fn reads_every_link_shape() {
        assert_eq!(parse_url("taskboard://task/T6"), Some(Target::Task(6)));
        assert_eq!(parse_url("taskboard://goal/G3"), Some(Target::Goal(3)));
        assert_eq!(parse_url("taskboard://#/?task=T6"), Some(Target::Task(6)));
        assert_eq!(parse_url("taskboard://tasks#/goals/G5"), Some(Target::Goal(5)));
        assert_eq!(parse_url("taskboard://task/t12"), Some(Target::Task(12)));
        assert_eq!(parse_url("taskboard://task/12"), Some(Target::Task(12)));
        assert_eq!(parse_url("taskboard://tasks#/?goal=G2&task=T9"), Some(Target::Task(9)));
        assert_eq!(parse_url("taskboard-dev://task/T6"), Some(Target::Task(6)));
        assert_eq!(parse_url("taskboard://issue/B4"), Some(Target::Issue(4)));
        assert_eq!(parse_url("taskboard-dev://issue/b4"), Some(Target::Issue(4)));
    }

    #[test]
    fn refuses_links_that_name_nothing() {
        assert_eq!(parse_url("taskboard://"), None);
        assert_eq!(parse_url("taskboard://tasks"), None);
        assert_eq!(parse_url("taskboard://task/G6"), None);
        assert_eq!(parse_url("taskboard://goal/T6"), None);
        assert_eq!(parse_url("taskboard://issue/T6"), None);
        assert_eq!(parse_url("taskboard://task/T0"), None);
        assert_eq!(parse_url("https://example.com/task/T6"), None);
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 12, 18, 0, 0).unwrap()
    }

    fn task(extra: Value) -> Value {
        let mut t = json!({
            "ref": "T6", "title": "Fix the thing", "project": "midna", "status": "working", "failed": false,
            "blocked": false, "waiting": null, "updated_at": "2026-10-12T17:05:00Z",
            "goal": {"ref": "G2", "name": "Polish"},
            "session": {"name": "T6 Fix the thing"},
            "pr": null,
            "context": {"where": {"branch": "feat/thing"}, "done": ["Wrote the parser"], "next": ["Add tests"]},
        });
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        t
    }

    #[test]
    fn a_working_task_shows_its_terminal_branch_and_checkpoint() {
        assert_eq!(
            task_preview(&task(json!({})), &now()),
            json!({
                "title": "T6 · Fix the thing",
                "subtitle": "G2 · Polish · midna",
                "status": {"label": "Working", "tone": "busy"},
                "fields": [["Terminal", "T6 Fix the thing"], ["Branch", "feat/thing"], ["Updated", "5:05 PM"]],
                "lines": ["Done: Wrote the parser", "Next: Add tests"],
                "open_label": "Open task",
            })
        );
    }

    #[test]
    fn each_task_state_has_its_pill() {
        let pill = |extra: Value| task_preview(&task(extra), &now())["status"].clone();
        assert_eq!(pill(json!({"status": "done"})), json!({"label": "Done", "tone": "ok"}));
        assert_eq!(pill(json!({"status": "done", "failed": true})), json!({"label": "Failed", "tone": "err"}));
        assert_eq!(pill(json!({"status": "needs"})), json!({"label": "Needs you", "tone": "warn"}));
        assert_eq!(pill(json!({"status": "queued", "blocked": true})), json!({"label": "Blocked", "tone": "warn"}));
        assert_eq!(pill(json!({"status": "queued", "waiting": "Waits for T5"})), json!({"label": "Waiting", "tone": "idle"}));
        assert_eq!(pill(json!({"status": "queued"})), json!({"label": "Queued", "tone": "idle"}));
        assert_eq!(pill(json!({"status": "planned"})), json!({"label": "Planned", "tone": "idle"}));
    }

    #[test]
    fn a_finished_task_shows_its_pr_and_checks() {
        let pr = |state: &str, checks: Value| {
            let t = task(json!({"status": "done", "session": null, "pr": {"repo": "midna", "num": 26, "state": state, "checks": checks}}));
            task_preview(&t, &now())["fields"].clone()
        };
        assert_eq!(pr("OPEN", json!("pass"))[1], json!(["PR", "midna#26 · checks pass"]));
        assert_eq!(pr("OPEN", json!("fail"))[1], json!(["PR", "midna#26 · checks failing"]));
        assert_eq!(pr("OPEN", json!("pending"))[1], json!(["PR", "midna#26 · checks running"]));
        assert_eq!(pr("OPEN", Value::Null)[1], json!(["PR", "midna#26"]));
        assert_eq!(pr("MERGED", json!("pass"))[1], json!(["PR", "midna#26 · merged"]));
        assert_eq!(pr("OPEN", json!("pass"))[0], json!(["Branch", "feat/thing"]));
    }

    #[test]
    fn a_task_without_a_goal_or_checkpoint_says_what_it_has() {
        let t = task(json!({"goal": null, "session": null, "context": null, "latest": "Started on it", "updated_at": "2026-10-03T21:14:00Z"}));
        let p = task_preview(&t, &now());
        assert_eq!(p["subtitle"], json!("midna"));
        assert_eq!(p["fields"], json!([["Updated", "Oct 3, 9:14 PM"]]));
        assert_eq!(p["lines"], json!(["Started on it"]));
    }

    #[test]
    fn long_checkpoints_are_cut_to_four_short_lines() {
        let long = "word ".repeat(100);
        let t = task(json!({"context": {"done": [long, "b", "c"], "next": ["d", "e", "f"]}}));
        let lines = task_preview(&t, &now())["lines"].as_array().unwrap().clone();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].as_str().unwrap().ends_with('…'));
        assert!(lines[0].as_str().unwrap().chars().count() <= LINE_MAX);
        assert_eq!(lines[2], json!("Next: d"));
    }

    #[test]
    fn clock_is_twelve_hour() {
        assert_eq!(clock("2026-10-12T00:07:00Z", &now()).as_deref(), Some("12:07 AM"));
        assert_eq!(clock("2026-10-12T13:30:00Z", &now()).as_deref(), Some("1:30 PM"));
        assert_eq!(clock("nope", &now()), None);
    }

    fn goal(extra: Value) -> Value {
        let mut g = json!({
            "ref": "G5", "name": "Stream protocol", "project": "taskboard", "done": 2, "total": 4,
            "active": 1, "needs": 0, "failed": 0, "blocked": 0, "queued": 1, "starting": 0, "paused": false,
            "prs_open": [12],
            "tasks": [
                {"ref": "T1", "title": "Done one", "status": "done", "failed": false},
                {"ref": "T3", "title": "Running one", "status": "working", "failed": false},
                {"ref": "T4", "title": "Queued one", "status": "queued", "failed": false},
            ],
        });
        for (k, v) in extra.as_object().unwrap() {
            g[k] = v.clone();
        }
        g
    }

    #[test]
    fn a_goal_shows_its_progress_and_running_tasks() {
        assert_eq!(
            goal_preview(&goal(json!({}))),
            json!({
                "title": "G5 · Stream protocol",
                "subtitle": "taskboard",
                "status": {"label": "1 running", "tone": "busy"},
                "fields": [["Tasks", "2 of 4 done"], ["Open PRs", "1"]],
                "lines": ["T3 · Running one"],
                "progress": {"done": 2, "total": 4},
                "open_label": "Open goal",
            })
        );
    }

    #[test]
    fn each_goal_state_has_its_pill() {
        let pill = |extra: Value| goal_preview(&goal(extra))["status"].clone();
        let idle = json!({"active": 0, "queued": 0});
        let with = |more: Value| {
            let mut v = idle.clone();
            for (k, x) in more.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        assert_eq!(pill(with(json!({"needs": 1}))), json!({"label": "Needs you", "tone": "warn"}));
        assert_eq!(pill(with(json!({"failed": 1}))), json!({"label": "Failed", "tone": "err"}));
        assert_eq!(pill(with(json!({"done": 4}))), json!({"label": "Done", "tone": "ok"}));
        assert_eq!(pill(with(json!({"done": 4, "misses": 2}))), json!({"label": "Outcome not met", "tone": "warn"}));
        assert_eq!(pill(with(json!({"done": 3, "review": 1}))), json!({"label": "In review", "tone": "busy"}));
        assert_eq!(pill(with(json!({"failed": 2, "review": 1}))), json!({"label": "In review", "tone": "busy"}));
        assert_eq!(pill(with(json!({"blocked": 1}))), json!({"label": "Blocked", "tone": "warn"}));
        assert_eq!(pill(with(json!({"paused": true}))), json!({"label": "Paused", "tone": "idle"}));
        assert_eq!(pill(with(json!({"queued": 2}))), json!({"label": "Queued", "tone": "idle"}));
        assert_eq!(pill(idle), json!({"label": "Idle", "tone": "idle"}));
    }

    #[test]
    fn an_empty_goal_has_no_progress_bar() {
        let p = goal_preview(&goal(json!({"done": 0, "total": 0, "tasks": [], "prs_open": []})));
        assert!(p.get("progress").is_none());
        assert_eq!(p["fields"], json!([["Tasks", "0 of 0 done"]]));
    }

    #[test]
    fn a_backlog_item_shows_its_kind_task_and_detail() {
        let b = json!({
            "ref": "B4", "title": "Login drops the session", "project": "midna", "state": "task", "kind_label": "Bug",
            "task_ref": "T9", "from": "Found by T3 · api · 2:05 PM", "goal": {"ref": "G2", "name": "Polish"},
            "detail": "First line\n\nSecond line",
        });
        assert_eq!(
            issue_preview(&b),
            json!({
                "title": "B4 · Login drops the session",
                "subtitle": "G2 · Polish · midna",
                "status": {"label": "Now a task", "tone": "ok"},
                "fields": [["Kind", "Bug"], ["Task", "T9"], ["From", "Found by T3 · api · 2:05 PM"]],
                "lines": ["First line", "Second line"],
                "open_label": "Open item",
            })
        );
        let open = json!({"ref": "B5", "title": "x", "project": "p", "state": "open", "goal": null, "task_ref": null});
        let p = issue_preview(&open);
        assert_eq!(p["status"], json!({"label": "Open", "tone": "warn"}));
        assert_eq!(p["subtitle"], json!("p"));
        assert_eq!(p["fields"], json!([]));
    }
}
