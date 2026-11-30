//! No PR visit starts while another one is live for the task: its reopen is pending, or the terminal it
//! went to is still working on it.

use std::sync::Arc;

use serde_json::{json, Value};
use taskboardd::api::{self, Query};
use taskboardd::app::App;
use taskboardd::config::Config;
use taskboardd::util::RowExt;
use taskboardd::{board, fields, midna, p, prflow, reports, waitsfor};

struct Board {
    app: Arc<App>,
    dir: tempfile::TempDir,
}

fn board() -> Board {
    board_with(|_| {})
}

fn board_with(set: impl FnOnce(&mut Config)) -> Board {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_tests(dir.path());
    set(&mut cfg);
    cfg.pr.watch = true;
    cfg.pr.wake = true;
    cfg.pr.agents_merge = Some(true);
    let repo = dir.path().join("webapp");
    std::fs::create_dir_all(&repo).unwrap();
    let app = App::for_tests(cfg);
    app.db
        .set_setting("midna_projects", Some(&json!([{"name": "webapp", "path": repo.to_string_lossy()}]).to_string()))
        .unwrap();
    Board { app, dir }
}

impl Board {
    fn report(&self, event: &str, session: &str, extra: Value) {
        let mut b = json!({"event": event, "session": session, "claude_session": format!("c-{session}"), "cwd": "", "git": {}});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        reports::handle(&self.app, b, false).unwrap_or_else(|e| panic!("{event}: {}", e.message));
    }
    fn add_session(&self, sid: &str, state: &str) {
        let repo = self.dir.path().join("webapp").to_string_lossy().to_string();
        midna::sync(&self.app, &[json!({"id": sid, "name": format!("Term {sid}"), "agent": "claude", "cwd": repo, "status": {"state": state}})], &[])
            .unwrap();
    }
    fn pr_task(&self) -> i64 {
        let body = json!({"title": "Ship it", "detail": "Do it.", "project": "webapp"});
        let id = api::dispatch(&self.app, "POST", "/tasks", &Query::new(), &body).unwrap()["id"].as_i64().unwrap();
        self.add_session("s1", "working");
        self.report("tb.take", "s1", json!({"task": format!("T{id}")}));
        self.report("tb.done", "s1", json!({"summary": "Done", "pr": "https://github.com/acme/webapp/pull/9"}));
        id
    }
    fn t(&self, id: i64) -> taskboardd::util::Row {
        board::get_task(&self.app, id).unwrap()
    }
    fn visits(&self) -> i64 {
        self.app.db.count("SELECT COUNT(*) FROM jobs WHERE purpose = 'pr'", p![]).unwrap()
    }
    fn step(&self, id: i64, rec: &Value) {
        self.app.db.tx(|| prflow::step(&self.app, &self.t(id), rec)).unwrap();
    }
    /// The reopen ran: its terminal (`sid`) is open, in `state`.
    fn opened(&self, sid: &str, state: &str) {
        self.add_session(sid, state);
        self.app
            .db
            .x("UPDATE jobs SET state = 'done', target = json_set(coalesce(target, '{}'), '$.session', ?) WHERE purpose = 'pr'", p![sid])
            .unwrap();
    }
}

fn failing(head: &str) -> Value {
    json!({"state": "OPEN", "head": head, "checks": [{"name": "ci", "state": "failed"}], "failed": ["ci"], "running": 0,
           "comments": 0, "approvals": 0, "review_decision": ""})
}

fn approved() -> Value {
    json!({"state": "OPEN", "head": "h1", "checks": [{"name": "ci", "state": "passed"}], "failed": [], "running": 0,
           "comments": 0, "approvals": 1, "review_decision": "APPROVED"})
}

#[test]
fn a_new_failure_waits_for_the_visit_still_at_work() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    b.step(id, &failing("h1"));
    assert_eq!(b.t(id).s("pr_phase"), Some("fix"));
    assert_eq!(b.visits(), 1);
    b.opened("s9", "working");
    b.step(id, &failing("h2"));
    assert_eq!(b.visits(), 1, "the fix visit is still at work in its terminal");
    b.app.db.x("UPDATE sessions SET status = 'idle' WHERE id = 's9'", p![]).unwrap();
    b.step(id, &failing("h3"));
    assert_eq!(b.visits(), 2, "it went idle without finishing: bring it back for the new failure");
}

#[test]
fn a_pending_reopen_blocks_every_other_visit() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    b.step(id, &failing("h1"));
    assert_eq!(b.visits(), 1);
    let t = b.t(id);
    assert_eq!(b.app.db.tx(|| prflow::follow_wake(&b.app, &t, "Rebase onto main.")).unwrap(), None);
    assert_eq!(b.app.db.tx(|| prflow::answer_in_new_tab(&b.app, &t, "Yes.")).unwrap(), None);
    assert_eq!(b.app.db.tx(|| prflow::wake(&b.app, &t, "fix", &failing("h1"), None)).unwrap(), None);
    assert_eq!(b.visits(), 1);
}

#[test]
fn a_follow_visit_at_work_holds_off_the_flow() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    let t = b.t(id);
    assert!(b.app.db.tx(|| prflow::follow_wake(&b.app, &t, "Rebase onto main.")).unwrap().is_some());
    b.opened("s9", "working");
    b.step(id, &failing("h1"));
    assert_eq!(b.visits(), 1, "the rebase visit is still at work");
}

#[test]
fn a_merged_pr_isnt_visited_again_on_a_stale_open_record() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    b.step(id, &approved());
    assert_eq!(b.t(id).s("pr_phase"), Some("merge"));
    assert_eq!(b.visits(), 1);
    b.opened("s9", "idle");
    b.app.db.tx(|| prflow::mark_merged(&b.app, &b.t(id), "agent")).unwrap();
    // A stream event laid over the record from before the merge still reads open.
    let mut stale = approved();
    stale["checks"] = json!([{"name": "ci", "state": "passed"}, {"name": "deploy", "state": "passed"}]);
    b.step(id, &stale);
    assert_eq!(b.t(id).s("pr_phase"), Some("merged"));
    assert_eq!(b.visits(), 1);
}

#[test]
fn quiet_pr_visits_open_in_the_background() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    let background = |phase: &str, rec: &Value| {
        let t = b.t(id);
        let jid = b.app.db.tx(|| prflow::wake(&b.app, &t, phase, rec, None)).unwrap().expect("a visit");
        let j = b.app.db.q1("SELECT * FROM jobs WHERE id = ?", p![jid]).unwrap().unwrap();
        b.app.db.x("DELETE FROM jobs WHERE id = ?", p![jid]).unwrap();
        midna::opens_in_background(&b.app, &j)
    };
    assert!(background("merge", &approved()));
    assert!(background("rebase", &approved()));
    assert!(background("steps", &approved()));
    assert!(!background("fix", &failing("h1")), "a fix is work the owner may want to watch");
    assert!(!background("comments", &approved()), "so is answering a reviewer");
}

#[test]
fn a_follow_up_that_cant_wake_yet_is_sent_once_it_can() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    let base = api::dispatch(&b.app, "POST", "/tasks", &Query::new(), &json!({"title": "Base", "project": "webapp"})).unwrap()["id"].as_i64().unwrap();
    b.app.db.x("UPDATE tasks SET status = 'done', pr_flow = '{\"head\": \"h1\"}' WHERE id = ?", p![base]).unwrap();
    b.app.db.x("UPDATE tasks SET waits_for = ? WHERE id = ?", p![json!([base]).to_string(), id]).unwrap();
    let follow = || b.app.db.tx(|| waitsfor::follow_ups(&b.app)).unwrap();
    assert_eq!(follow(), 0, "the first look only notes where the base is");
    b.app.db.x("UPDATE tasks SET pr_flow = '{\"head\": \"h2\"}' WHERE id = ?", p![base]).unwrap();
    // A visit still under way: the follow-up can't come in yet, so it isn't marked as told.
    b.app.db.insert("jobs", fields!["kind" => "agent", "purpose" => "pr", "task_id" => id, "state" => "pending", "args" => "{}"]).unwrap();
    assert_eq!(follow(), 0);
    assert_eq!(follow(), 0);
    b.app.db.x("UPDATE jobs SET state = 'done' WHERE purpose = 'pr'", p![]).unwrap();
    assert_eq!(follow(), 1, "the base's move still reaches it once the visit ends");
    assert_eq!(b.visits(), 2);
    assert_eq!(follow(), 0, "and only once");
}

/// The follow-up visit's prompt after a task this PR builds on moved from h1 to h2. The base task's
/// terminal last worked detached, so its recorded branch is `HEAD`.
fn moved_prompt(stacked: bool, base_pr: Value, own_rec: Value) -> String {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    let base = api::dispatch(&b.app, "POST", "/tasks", &Query::new(), &json!({"title": "Base", "project": "webapp"})).unwrap()["id"].as_i64().unwrap();
    let ctx = json!({"where": {"branch": "HEAD"}}).to_string();
    b.app.db.x("UPDATE tasks SET status = 'done', context = ?, pr_flow = ? WHERE id = ?", p![ctx, json!({"head": "h1", "rec": base_pr}).to_string(), base]).unwrap();
    let column = if stacked { "pr_after" } else { "waits_for" };
    let wanted = if stacked { json!(base) } else { json!([base]) };
    b.app.db.x(&format!("UPDATE tasks SET {column} = ?, pr_flow = ? WHERE id = ?"), p![wanted.to_string(), json!({"rec": own_rec}).to_string(), id]).unwrap();
    let follow = || b.app.db.tx(|| waitsfor::follow_ups(&b.app)).unwrap();
    assert_eq!(follow(), 0);
    b.app.db.x("UPDATE tasks SET pr_flow = json_set(pr_flow, '$.head', 'h2') WHERE id = ?", p![base]).unwrap();
    assert_eq!(follow(), 1);
    let job = b.app.db.q("SELECT * FROM jobs WHERE purpose = 'pr' ORDER BY id DESC", p![]).unwrap().remove(0);
    board::job_args(&job).st("prompt")
}

#[test]
fn a_stacked_pr_is_told_to_rebase_onto_its_base_branch_when_the_parent_moves() {
    let prompt = moved_prompt(true, json!({}), json!({"base": "feat/parent", "branch": "feat/child"}));
    assert!(prompt.contains("git rebase --onto origin/feat/parent h1 <your branch>"), "{prompt}");
    assert!(!prompt.contains("origin/HEAD"), "{prompt}");
}

#[test]
fn a_moved_dependency_is_named_by_its_pr_branch_not_a_detached_head() {
    let prompt = moved_prompt(false, json!({"branch": "feat/base"}), json!({"base": "main", "branch": "feat/child"}));
    assert!(prompt.contains("git rebase --onto origin/feat/base h1 <your branch>"), "{prompt}");
    assert!(!prompt.contains("origin/HEAD"), "{prompt}");
}

/// A done PR task (on `feat/child`) that waits for a base task whose PR head is `old`, with the base's
/// first look already recorded. Returns the task and the base.
fn waits_on_base(b: &Board, old: &str) -> (i64, i64) {
    let id = b.pr_task();
    b.add_session("s1", "idle");
    let base = api::dispatch(&b.app, "POST", "/tasks", &Query::new(), &json!({"title": "Base", "project": "webapp"})).unwrap()["id"].as_i64().unwrap();
    let flow = json!({"head": old, "rec": {"branch": "feat/base"}}).to_string();
    b.app.db.x("UPDATE tasks SET status = 'done', pr_flow = ? WHERE id = ?", p![flow, base]).unwrap();
    let own = json!({"rec": {"base": "main", "branch": "feat/child"}}).to_string();
    b.app.db.x("UPDATE tasks SET waits_for = ?, pr_flow = ? WHERE id = ?", p![json!([base]).to_string(), own, id]).unwrap();
    assert_eq!(follow(b), 0, "the first look only notes where the base is");
    (id, base)
}

fn follow(b: &Board) -> i64 {
    b.app.db.tx(|| waitsfor::follow_ups(&b.app)).unwrap()
}

fn move_base(b: &Board, base: i64, head: &str) {
    b.app.db.x("UPDATE tasks SET pr_flow = json_set(pr_flow, '$.head', ?) WHERE id = ?", p![head, base]).unwrap();
}

fn last_prompt(b: &Board) -> String {
    let job = b.app.db.q("SELECT * FROM jobs WHERE purpose = 'pr' ORDER BY id DESC", p![]).unwrap().remove(0);
    board::job_args(&job).st("prompt")
}

fn sh(dir: &std::path::Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The project folder as a git repo whose `feat/child` branch holds the commit returned, plus a stray
/// commit on no branch at all.
fn child_repo(b: &Board) -> (String, String) {
    let repo = b.dir.path().join("webapp");
    sh(&repo, &["init", "-q", "-b", "main"]);
    sh(&repo, &["-c", "user.email=t@example.com", "-c", "user.name=T", "commit", "-q", "--allow-empty", "-m", "First"]);
    let on_branch = sh(&repo, &["rev-parse", "HEAD"]);
    sh(&repo, &["branch", "feat/child"]);
    let stray = sh(&repo, &["-c", "user.email=t@example.com", "-c", "user.name=T", "commit-tree", "HEAD^{tree}", "-m", "Stray"]);
    (on_branch, stray)
}

#[test]
fn a_base_whose_head_did_not_change_sends_no_rebase_prompt() {
    let b = board();
    let (id, base) = waits_on_base(&b, "4147d83907b9aa");
    let visits = b.visits();
    // Last seen merged, now not (its stack's merge was dropped): the head is the same, so nothing moved.
    b.app
        .db
        .x(&format!("UPDATE tasks SET pr_flow = json_set(pr_flow, '$.follow.\"{base}\".merged', json('true')) WHERE id = ?"), p![id])
        .unwrap();
    assert_eq!(follow(&b), 0);
    assert_eq!(b.visits(), visits, "no visit to replay onto the same commit");
    assert_eq!(follow(&b), 0, "and the base's state is recorded, so it stays quiet");
    move_base(&b, base, "5555aaaa5555bb");
    assert_eq!(follow(&b), 1, "a real move still reaches it");
    assert!(last_prompt(&b).contains("moved from 4147d83907b9 to 5555aaaa5555"), "{}", last_prompt(&b));
}

/// A head-merge child (on `feat/child`) whose PR goes into the parent's branch `feat/base`, with the
/// parent's head `old` already recorded. Returns the child and the parent.
fn head_merge_child(b: &Board, old: &str) -> (i64, i64) {
    let (id, base) = waits_on_base(b, old);
    let own = json!({"base": "feat/base", "branch": "feat/child"});
    b.app
        .db
        .x(
            "UPDATE tasks SET waits_for = NULL, pr_after = ?, stack_merge = 'head', pr_flow = json_set(pr_flow, '$.rec', json(?)) WHERE id = ?",
            p![base, own.to_string(), id],
        )
        .unwrap();
    (id, base)
}

fn stray_commit(b: &Board, msg: &str) -> String {
    let repo = b.dir.path().join("webapp");
    sh(&repo, &["-c", "user.email=t@example.com", "-c", "user.name=T", "commit-tree", "HEAD^{tree}", "-m", msg])
}

fn diverged_alerts(b: &Board, id: i64) -> Vec<Value> {
    let key = format!("diverged:T{id}:");
    taskboardd::dispatch::alerts(&b.app).into_iter().filter(|a| a["key"].as_str().is_some_and(|k| k.starts_with(&key))).collect()
}

fn log_of(b: &Board, id: i64) -> Vec<String> {
    b.app.db.q("SELECT text FROM events WHERE task_id = ? ORDER BY id", p![id]).unwrap().iter().map(|e| e.st("text")).collect()
}

#[test]
fn a_head_merge_child_that_missed_a_parent_move_is_told_to_rebase_from_the_tip_it_is_built_on() {
    let b = board();
    let (built_on, _) = child_repo(&b);
    let (id, base) = head_merge_child(&b, &built_on);
    move_base(&b, base, "2222aaaa2222bb");
    assert_eq!(follow(&b), 1, "the first move is told as before");
    // That visit ends without the child rebasing, so its branch still lacks the parent's new tip.
    b.app.db.x("UPDATE jobs SET state = 'done' WHERE purpose = 'pr'", p![]).unwrap();
    move_base(&b, base, "3333aaaa3333bb");
    assert_eq!(follow(&b), 1, "it missed the first move, but is still told how to catch up");
    let old: String = built_on.chars().take(12).collect();
    let prompt = last_prompt(&b);
    assert!(prompt.contains(&format!("git rebase --onto origin/feat/base {old} <your branch>")), "{prompt}");
    assert!(prompt.contains(&format!("built on its older tip {old}, not 2222aaaa2222")), "{prompt}");
    assert!(!log_of(&b, id).iter().any(|t| t.contains("Didn't ask it to rebase")), "{:?}", log_of(&b, id));
    assert!(diverged_alerts(&b, id).is_empty());
}

#[test]
fn a_child_built_on_none_of_the_parent_s_tips_is_flagged_as_diverged_once() {
    let b = board();
    child_repo(&b);
    let stray = stray_commit(&b, "Stray");
    let (id, base) = head_merge_child(&b, &stray);
    let visits = b.visits();
    move_base(&b, base, "2222aaaa2222bb");
    assert_eq!(follow(&b), 0, "there's no commit of its parent on its branch to replay from");
    assert_eq!(b.visits(), visits);
    let alerts = diverged_alerts(&b, id);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0]["text"].as_str().unwrap_or("").contains("Rebuild it on origin/feat/base"), "{alerts:?}");
    taskboardd::dispatch::clear_alerts(&b.app, None, alerts[0]["id"].as_str()).unwrap();
    let notes = |b: &Board| log_of(b, id).iter().filter(|t| t.contains("Diverged from")).count();
    assert_eq!(notes(&b), 1);
    move_base(&b, base, "3333aaaa3333bb");
    assert_eq!(follow(&b), 0);
    assert_eq!(notes(&b), 1, "flagged once, not on every move");
    assert!(diverged_alerts(&b, id).is_empty(), "and not raised again once dismissed");
}

#[test]
fn a_diverged_child_that_catches_up_is_told_of_the_next_move_and_its_flag_comes_down() {
    let b = board();
    child_repo(&b);
    let (stray, rebuilt) = (stray_commit(&b, "Stray"), stray_commit(&b, "Rebuilt"));
    let (id, base) = head_merge_child(&b, &stray);
    move_base(&b, base, &rebuilt);
    assert_eq!(follow(&b), 0);
    assert_eq!(diverged_alerts(&b, id).len(), 1);
    sh(&b.dir.path().join("webapp"), &["branch", "-f", "feat/child", &rebuilt]);
    move_base(&b, base, "4444aaaa4444bb");
    assert_eq!(follow(&b), 1);
    let old: String = rebuilt.chars().take(12).collect();
    assert!(last_prompt(&b).contains(&format!("git rebase --onto origin/feat/base {old} <your branch>")), "{}", last_prompt(&b));
    assert!(diverged_alerts(&b, id).is_empty());
}

#[test]
fn an_old_head_on_the_task_s_branch_still_gets_the_onto_command() {
    let b = board();
    let (on_branch, _) = child_repo(&b);
    let (_, base) = waits_on_base(&b, &on_branch);
    move_base(&b, base, "5555aaaa5555bb");
    assert_eq!(follow(&b), 1);
    let old: String = on_branch.chars().take(12).collect();
    assert!(last_prompt(&b).contains(&format!("git rebase --onto origin/feat/base {old} <your branch>")), "{}", last_prompt(&b));
}

#[test]
fn the_base_of_an_open_head_merge_stack_is_told_of_a_move_only_once_the_stack_merges() {
    let b = board();
    let (id, base) = waits_on_base(&b, "h1");
    let kid = api::dispatch(&b.app, "POST", "/tasks", &Query::new(), &json!({"title": "Kid", "project": "webapp"})).unwrap()["id"].as_i64().unwrap();
    b.app
        .db
        .x("UPDATE tasks SET status = 'done', pr_after = ?, stack_merge = 'head', pr_num = 10, pr_state = 'OPEN' WHERE id = ?", p![id, kid])
        .unwrap();
    let visits = b.visits();
    move_base(&b, base, "h2");
    assert_eq!(follow(&b), 0, "rebasing it now would break its head-merge child's PR");
    assert_eq!(b.visits(), visits);
    b.app.db.x("UPDATE tasks SET pr_state = 'MERGED', pr_phase = 'merged' WHERE id = ?", p![kid]).unwrap();
    assert_eq!(follow(&b), 1, "the move it missed reaches it once the child has merged into it");
    assert!(last_prompt(&b).contains("git rebase --onto origin/feat/base h1 <your branch>"), "{}", last_prompt(&b));
}

/// A commit on `parent` in the project's repo.
fn commit_on(b: &Board, parent: &str, msg: &str) -> String {
    let repo = b.dir.path().join("webapp");
    sh(&repo, &["-c", "user.email=t@example.com", "-c", "user.name=T", "commit-tree", "HEAD^{tree}", "-p", parent, "-m", msg])
}

/// The base task's PR merges into main with its head at `head`, and the repo's copy of origin's main
/// is at `origin_main`.
fn merge_base(b: &Board, base: i64, head: &str, origin_main: &str) {
    sh(&b.dir.path().join("webapp"), &["update-ref", "refs/remotes/origin/main", origin_main]);
    b.app
        .db
        .x(
            "UPDATE tasks SET pr_state = 'MERGED', pr_phase = 'merged', pr_flow = json_set(pr_flow, '$.head', ?, '$.rec.base', 'main') WHERE id = ?",
            p![head, base],
        )
        .unwrap();
}

fn follow_record(b: &Board, id: i64, base: i64) -> Value {
    let flow: Value = serde_json::from_str(&b.t(id).st("pr_flow")).unwrap();
    flow["follow"][base.to_string()].clone()
}

fn kept_note(b: &Board, id: i64) -> bool {
    log_of(b, id).iter().any(|t| t.contains("already holds it, so it wasn't asked to rebase"))
}

#[test]
fn a_merged_base_the_branch_already_holds_sends_no_rebase_under_the_conflicts_policy() {
    let b = board();
    let (held, _) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &held);
    let visits = b.visits();
    let merge = commit_on(&b, &held, "Merge feat/base");
    merge_base(&b, base, &held, &merge);
    assert_eq!(follow(&b), 0, "a rebase would only rewrite its commits and start its builds again");
    assert_eq!(b.visits(), visits);
    assert!(kept_note(&b, id), "{:?}", log_of(&b, id));
    assert_eq!(follow_record(&b, id, base)["merged"], json!(true), "the merge is recorded");
    assert_eq!(follow(&b), 0);
    assert_eq!(b.visits(), visits);
}

#[test]
fn a_merged_base_the_branch_already_holds_still_sends_the_rebase_under_the_moved_policy() {
    let b = board_with(|c| c.pr.rebase = taskboardd::config::RebasePolicy::Moved);
    let (held, _) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &held);
    let merge = commit_on(&b, &held, "Merge feat/base");
    merge_base(&b, base, &held, &merge);
    assert_eq!(follow(&b), 1);
    let old: String = held.chars().take(12).collect();
    let prompt = last_prompt(&b);
    assert!(prompt.contains("was merged.") && prompt.contains(&format!("git rebase --onto origin/<your base, usually main> {old} <your branch>")), "{prompt}");
    assert!(!kept_note(&b, id));
}

#[test]
fn a_merged_base_whose_last_head_the_branch_lacks_still_sends_the_rebase() {
    let b = board();
    let (built_on, _) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &built_on);
    // It moved and merged between two looks: the child is built on its older tip.
    let last = commit_on(&b, &built_on, "More base work");
    merge_base(&b, base, &last, &last);
    assert_eq!(follow(&b), 1);
    let old: String = built_on.chars().take(12).collect();
    let prompt = last_prompt(&b);
    assert!(prompt.contains("was merged.") && prompt.contains(&format!("git rebase --onto origin/<your base, usually main> {old} <your branch>")), "{prompt}");
    assert!(!kept_note(&b, id));
}

#[test]
fn a_squash_merged_base_sends_the_rebase_once_origin_still_lacks_its_head() {
    let b = board();
    let (held, _) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &held);
    let visits = b.visits();
    // Squashed: origin's main has the change in a commit of its own, not the base's head.
    let squash = stray_commit(&b, "Base (squashed)");
    merge_base(&b, base, &held, &squash);
    assert_eq!(follow(&b), 0, "origin's main may not be fetched yet");
    assert_eq!(follow(&b), 0);
    assert_eq!(b.visits(), visits);
    assert_eq!(follow_record(&b, id, base)["merged"], json!(false), "not recorded as merged, so it's looked at again");
    let long_ago = taskboardd::util::iso(taskboardd::util::now_ts() - 3600.0);
    b.app
        .db
        .x(&format!("UPDATE tasks SET pr_flow = json_set(pr_flow, '$.follow.\"{base}\".merge_seen', ?) WHERE id = ?"), p![long_ago, id])
        .unwrap();
    assert_eq!(follow(&b), 1, "still missing after the fetches it waited for: its commits are duplicates to drop");
    let old: String = held.chars().take(12).collect();
    assert!(last_prompt(&b).contains(&format!("git rebase --onto origin/<your base, usually main> {old} <your branch>")), "{}", last_prompt(&b));
    assert!(!kept_note(&b, id));
    assert_eq!(follow(&b), 0, "and only once");
}

#[test]
fn a_merge_not_yet_fetched_is_kept_once_the_fetch_shows_it() {
    let b = board();
    let (held, stale) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &held);
    let visits = b.visits();
    merge_base(&b, base, &held, &stale);
    assert_eq!(follow(&b), 0);
    let merge = commit_on(&b, &held, "Merge feat/base");
    sh(&b.dir.path().join("webapp"), &["update-ref", "refs/remotes/origin/main", &merge]);
    assert_eq!(follow(&b), 0);
    assert_eq!(b.visits(), visits);
    assert!(kept_note(&b, id), "{:?}", log_of(&b, id));
    assert_eq!(follow_record(&b, id, base)["merged"], json!(true));
    assert!(follow_record(&b, id, base).get("merge_seen").is_none());
}

#[test]
fn a_kept_merge_is_noted_once_even_while_another_base_s_move_waits_to_be_told() {
    let b = board();
    let (held, _) = child_repo(&b);
    let (id, base) = waits_on_base(&b, &held);
    let other = api::dispatch(&b.app, "POST", "/tasks", &Query::new(), &json!({"title": "Other", "project": "webapp"})).unwrap()["id"].as_i64().unwrap();
    let flow = json!({"head": held, "rec": {"branch": "feat/other"}}).to_string();
    b.app.db.x("UPDATE tasks SET status = 'done', pr_flow = ? WHERE id = ?", p![flow, other]).unwrap();
    b.app.db.x("UPDATE tasks SET waits_for = ? WHERE id = ?", p![json!([base, other]).to_string(), id]).unwrap();
    assert_eq!(follow(&b), 0, "the first look at the other base");
    let merge = commit_on(&b, &held, "Merge feat/base");
    merge_base(&b, base, &held, &merge);
    move_base(&b, other, &commit_on(&b, &held, "More other work"));
    // A visit under way: the other base's move can't be told yet, so nothing is recorded.
    b.app.db.insert("jobs", fields!["kind" => "agent", "purpose" => "pr", "task_id" => id, "state" => "pending", "args" => "{}"]).unwrap();
    let notes = |b: &Board| log_of(b, id).iter().filter(|t| t.contains("already holds it, so it wasn't asked to rebase")).count();
    assert_eq!(follow(&b), 0);
    assert_eq!(follow(&b), 0);
    assert_eq!(notes(&b), 0, "noted only with the record it goes with");
    b.app.db.x("UPDATE jobs SET state = 'done' WHERE purpose = 'pr'", p![]).unwrap();
    assert_eq!(follow(&b), 1, "the other base's move is told");
    assert!(!last_prompt(&b).contains("was merged."), "{}", last_prompt(&b));
    assert_eq!(notes(&b), 1);
    assert_eq!(follow(&b), 0);
    assert_eq!(notes(&b), 1, "and only once");
}

#[test]
fn a_merge_visit_while_pr_builds_are_stopped_is_told_to_ignore_the_checks_not_that_they_are_green() {
    let b = board();
    let id = b.pr_task();
    b.add_session("s1", "idle");
    api::dispatch(&b.app, "POST", "/pr-builds", &Query::new(), &json!({"stopped": true})).unwrap();
    let mut rec = approved();
    rec["checks"] = json!([{"name": "ci", "state": "failed"}]);
    b.step(id, &rec);
    assert_eq!(b.t(id).s("pr_phase"), Some("merge"));
    let job = b.app.db.q("SELECT * FROM jobs WHERE purpose = 'pr'", p![]).unwrap().remove(0);
    let prompt = board::job_args(&job).st("prompt");
    assert!(prompt.contains("PR builds are stopped: ignore its checks"), "{prompt}");
    assert!(!prompt.contains("green"), "{prompt}");
}
