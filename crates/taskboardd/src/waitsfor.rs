//! Tasks that need another task's work first (`tb wait-for T<n>`).

use serde_json::{json, Value};

use crate::app::App;
use crate::board;
use crate::util::*;
use crate::{deliver, fields, hours, p, prflow};

pub const FOLLOW: &str = "follow";

pub fn ids(t: &Row) -> Vec<i64> {
    jloads_arr(t.s("waits_for"))
        .iter()
        .filter_map(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
        .collect()
}

/// Every task this one needs first: what it waits for, and the task it stacks on (`stack.rs`).
pub fn deps(t: &Row) -> Vec<i64> {
    let mut all = ids(t);
    if let Some(p) = crate::stack::parent_id(t) {
        if !all.contains(&p) {
            all.push(p);
        }
    }
    all
}

/// The task ids in a list of refs (`T4 T5`, `T4,T5`, `["T4", 5]`), each once; `none` is skipped.
pub fn ref_ids(value: &Value) -> Result<Vec<i64>> {
    let items: Vec<String> = match value {
        Value::Null => vec![],
        Value::String(s) => s.replace(',', " ").split_whitespace().map(|x| x.to_string()).collect(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string())).collect(),
        other => vec![other.to_string()],
    };
    let mut out: Vec<i64> = vec![];
    for v in items.iter().filter(|v| !v.eq_ignore_ascii_case("none")) {
        if let Some(n) = parse_ref_str(v, "task")? {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    Ok(out)
}

pub fn clean(app: &App, value: &Value, t: Option<&Row>) -> Result<Option<String>> {
    let mut out: Vec<i64> = vec![];
    for n in ref_ids(value)? {
        if let Some(t) = t {
            if n == t.id() {
                return err(400, "A task can't wait for itself.");
            }
        }
        let other = board::get_task(app, n)?;
        if let Some(t) = t {
            if let Some(why) = cross_project_refusal(app, t, &other) {
                return err(409, why);
            }
            if reaches(app, n, t.id(), &mut vec![])? {
                return err(409, format!("{} already waits for {}, so this would wait forever.", rf("task", n), rf("task", t.id())));
            }
            if let Some(why) = crate::order_cycle::refusal(app, t, n)? {
                return err(409, why);
            }
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    Ok(if out.is_empty() { None } else { Some(jdumps(&json!(out))) })
}

/// Why `t` may not wait for `other`: it's in a project `t`'s project isn't allowed to wait on. None when it may.
/// Names the project that isn't allowed and the owner's `tb project set` line that allows it, keeping the
/// projects already allowed (`--waits-on` replaces the list), and tells the agent to ask the owner with
/// that line rather than run it or give up on the wait.
pub fn cross_project_refusal(app: &App, t: &Row, other: &Row) -> Option<String> {
    let (mine, theirs) = (t.st("project"), other.st("project"));
    if crate::projects::may_wait_on(app, &mine, &theirs) {
        return None;
    }
    let allowed = crate::projects::waits_on(app, &mine);
    let may = match allowed.as_slice() {
        [] => format!("{mine}'s own"),
        _ => format!("{mine}'s and {}'s", crate::dispatch::say_refs(&allowed)),
    };
    let set = [allowed.clone(), vec![theirs.clone()]].concat().join(",");
    let (tb, owner, me, it) = (board::tb_cmd(app), &app.cfg.owner, rf("task", t.id()), rf("task", other.id()));
    Some(format!(
        "{it} is in {theirs}, and {mine}'s tasks may only wait for {may}, so {me} can't wait for it. \
         Allowing {mine}'s tasks to wait for {theirs}'s is {owner}'s call:\n  {tb} project set {mine} --waits-on {set}\n\
         Don't run that yourself. If {me} needs {it} first, ask {owner} with {tb} question and put that line in the \
         question; once it's set, record the wait for {it} with {tb} wait-for."
    ))
}

/// What `tb task new` and `tb start` say when this terminal's task makes or starts tasks whose title or detail
/// names it ("Blocks T12", "report the SHA on T12"): the exact `tb wait-for` line that parks it on them. An
/// agent that only says it will wait records nothing, so nothing brings its conversation back. Only a mention
/// of the task's own ref counts, and it's never recorded for the agent: the mention may be a note, not a need.
/// None when no such task names it, or it waits for them already.
pub fn caller_needs_line(app: &App, via: Option<&str>, targets: &[i64]) -> Result<Option<String>> {
    let Some(me) = board::task_for_session(app, via)? else { return Ok(None) };
    let mine = crate::human::task_ref(&me);
    let have = ids(&me);
    let (mut may, mut refused) = (vec![], vec![]);
    for &n in targets {
        if n == me.id() || have.contains(&n) {
            continue;
        }
        let Some(o) = board::find_task(app, Some(n))? else { continue };
        if ready(Some(&o)) || !names(&format!("{}\n{}", o.st("title"), o.st("detail")), &mine) || reaches(app, n, me.id(), &mut vec![])? {
            continue;
        }
        match cross_project_refusal(app, &me, &o) {
            Some(why) => refused.push(format!("{} names {mine}. {why}", crate::human::task_ref(&o))),
            None => may.push(crate::human::task_ref(&o)),
        }
    }
    let mut out = vec![];
    if !may.is_empty() {
        let (them, it, done) = match may.as_slice() {
            [one] => (format!("{one} names"), "it", "it's done"),
            _ => (format!("{} name", crate::dispatch::say_refs(&may)), "them", "they're done"),
        };
        out.push(format!(
            "{them} {mine}, so {mine} may need {it} first. If {mine} can't go on until then, record the wait now and end your \
             turn; the board carries this conversation on once {done}:\n  {} wait-for {} --why \"<what {mine} needs>\"\n\
             Only saying you'll wait records nothing, and nothing brings this conversation back.",
            board::tb_cmd(app),
            may.join(" ")
        ));
    }
    out.extend(refused);
    Ok(if out.is_empty() { None } else { Some(out.join("\n")) })
}

/// Whether `text` names the ref `r` (T12, not T120 or AT12).
fn names(text: &str, r: &str) -> bool {
    text.match_indices(r).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + r.len()..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

pub fn reaches(app: &App, start: i64, target: i64, seen: &mut Vec<i64>) -> Result<bool> {
    if start == target {
        return Ok(true);
    }
    if seen.contains(&start) {
        return Ok(false);
    }
    seen.push(start);
    let Some(t) = board::find_task(app, Some(start))? else { return Ok(false) };
    for n in deps(&t) {
        if reaches(app, n, target, seen)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn label(app: &App, other: &Row) -> Result<String> {
    let g = board::find_goal(app, other.i("goal_id"))?;
    Ok(crate::human::task_ref(other) + &g.map(|g| format!(" ({})", rf("goal", g.id()))).unwrap_or_default())
}

pub fn ready(other: Option<&Row>) -> bool {
    other.map(|o| (o.s("status") == Some("done") && !o.b("failed")) || crate::human::released(o)).unwrap_or(false)
}

/// The tasks this one waits for until their PR merges, not just until they're done (`tb wait-for --merged`).
pub fn merged_ids(t: &Row) -> Vec<i64> {
    board::task_context(t)
        .get("waits_merged")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        .unwrap_or_default()
}

/// Adds tasks to the ones this one waits for until their PR merges.
pub fn set_merged(app: &App, t: &Row, wanted: &[i64]) -> Result<()> {
    let mut ctx = board::task_context(t);
    let mut all = merged_ids(t);
    for n in wanted {
        if !all.contains(n) {
            all.push(*n);
        }
    }
    ctx.insert("waits_merged".into(), json!(all));
    board::save_context(app, t.id(), &ctx, false)
}

/// Stops `t` waiting for the tasks in `value` (`tb wait-for --drop`), merge waits too, and keeps its
/// other waits. The task it stacks on isn't a wait to drop: `tb task set --stack-on none` ends that.
pub fn drop(app: &App, t: &Row, value: &Value) -> Result<Vec<i64>> {
    let gone = ref_ids(value)?;
    if gone.is_empty() {
        return err(400, "Say which wait to drop, for example: tb wait-for --drop T14.");
    }
    let waits = ids(t);
    let me = rf("task", t.id());
    for n in &gone {
        if crate::stack::parent_id(t) == Some(*n) {
            return err(409, format!("{me} stacks on {}, so it needs its PR merged: tb task set {me} --stack-on none stops that.", rf("task", *n)));
        }
        if !waits.contains(n) {
            return err(400, format!("{me} doesn't wait for {}.", rf("task", *n)));
        }
    }
    let rest: Vec<i64> = waits.into_iter().filter(|n| !gone.contains(n)).collect();
    let rest = if rest.is_empty() { None } else { Some(jdumps(&json!(rest))) };
    board::update_task(app, t.id(), fields!["waits_for" => rest])?;
    let t = board::get_task(app, t.id())?;
    let until_merged = merged_ids(&t);
    if until_merged.iter().any(|n| gone.contains(n)) {
        let mut ctx = board::task_context(&t);
        let left: Vec<i64> = until_merged.into_iter().filter(|n| !gone.contains(n)).collect();
        if left.is_empty() {
            ctx.remove("waits_merged");
        } else {
            ctx.insert("waits_merged".into(), json!(left));
        }
        board::save_context(app, t.id(), &ctx, false)?;
    }
    Ok(gone)
}

/// Forgets every merge wait (`tb wait-for none`).
pub fn clear_merged(app: &App, t: &Row) -> Result<()> {
    let mut ctx = board::task_context(t);
    if ctx.remove("waits_merged").is_some() {
        board::save_context(app, t.id(), &ctx, false)?;
    }
    Ok(())
}

fn pr_merged(o: &Row) -> bool {
    o.st("pr_state").eq_ignore_ascii_case("MERGED") || o.s("pr_phase") == Some("merged")
}

pub fn pr_declined(o: &Row) -> bool {
    matches!(o.st("pr_state").to_uppercase().as_str(), "CLOSED" | "DECLINED" | "SUPERSEDED") || o.s("pr_phase") == Some("declined")
}

/// The commit someone said its work landed in on the main branch outside its PR (`tb task set --landed`).
pub fn landed(o: &Row) -> Option<&str> {
    o.s("landed").filter(|s| !s.is_empty())
}

/// Done, and its PR is open: neither merged nor declined.
fn pr_open(o: &Row) -> bool {
    ready(Some(o)) && o.i("pr_num").is_some() && !pr_merged(o) && !pr_declined(o)
}

/// Turns a wait on a done task whose PR is still open into a tail-merge stack on that PR (`stack.rs`), so
/// the task's branch starts from that PR's branch and its PR goes into it and waits for it to merge,
/// instead of building on unmerged work its own PR into main would carry. Run before the task's
/// worktree is cut or its conversation carries on. A wait for a merged PR, a `--merged` wait, another
/// project's task and a task that stacks already stay as they are. The parent's id when it stacked.
pub fn stack_on_open(app: &App, t: &Row) -> Result<Option<i64>> {
    if crate::stack::parent_id(t).is_some() || crate::samepr::anchor_id(t).is_some() {
        return Ok(None);
    }
    let waits = ids(t);
    let until_merged = merged_ids(t);
    for n in waits.iter().copied().filter(|n| !until_merged.contains(n)) {
        let Some(o) = board::find_task(app, Some(n))? else { continue };
        if o.s("project") != t.s("project") || crate::human::is(&o) || !pr_open(&o) {
            continue;
        }
        let Some(b) = crate::stack::branch(&o) else { continue };
        let rest: Vec<i64> = waits.iter().copied().filter(|x| *x != n).collect();
        let rest = if rest.is_empty() { None } else { Some(jdumps(&json!(rest))) };
        board::update_task(app, t.id(), fields!["waits_for" => rest, "pr_after" => n, "stack_merge" => null])?;
        let pr = o.i0("pr_num");
        board::log_event(
            app,
            t.id(),
            board::BOARD,
            "note",
            &format!(
                "Stacks on {}: its PR #{pr} isn't merged yet, so this task's branch starts from {b} and its PR goes into {b} until #{pr} merges",
                rf("task", n)
            ),
        )?;
        return Ok(Some(n));
    }
    Ok(None)
}

/// Whether the task's PR, once merged, has its work on the main branch: it isn't a head merge (`stack.rs`),
/// or the parent it merged into is there too. A head merge lands in its parent's branch, so it only
/// reaches the main branch with the bottom PR of its stack, and not at all while a push to that branch
/// has dropped its commits (`stack_drop.rs`).
pub fn stack_landed(app: &App, t: &Row) -> Result<bool> {
    let mut t = t.clone();
    for _ in 0..64 {
        if !crate::stack::head(&t) {
            return Ok(true);
        }
        if crate::stack_drop::dropped(&t) {
            return Ok(false);
        }
        let Some(p) = crate::stack::parent(app, &t)? else { return Ok(true) };
        if !pr_merged(&p) {
            return Ok(false);
        }
        t = p;
    }
    Ok(false)
}

/// Its work is on the main branch: its PR merged there, or it landed another way.
pub fn on_main(app: &App, t: &Row) -> Result<bool> {
    Ok(landed(t).is_some() || (pr_merged(t) && stack_landed(app, t)?))
}

/// The head-merge tasks whose PR merged into this task's branch, to count as merged once it reaches the main branch.
pub fn head_merged_children(app: &App, id: i64) -> Result<Vec<Row>> {
    let kids = app.db.q("SELECT * FROM tasks WHERE pr_after = ? AND id != ? AND stack_merge = 'head' ORDER BY id", p![id, id])?;
    Ok(kids.into_iter().filter(pr_merged).collect())
}

/// The bottom PR of a head-merged task's stack, the one that takes it to the main branch.
fn stack_bottom(app: &App, t: &Row) -> Result<Option<Row>> {
    let mut b = None;
    let mut t = t.clone();
    for _ in 0..64 {
        if !crate::stack::head(&t) {
            break;
        }
        let Some(p) = crate::stack::parent(app, &t)? else { break };
        b = Some(p.clone());
        t = p;
    }
    Ok(b)
}

/// The task in a head-merged task's stack whose merged commits a push dropped (`stack_drop.rs`), and the
/// task whose branch lost them.
fn dropped_in(app: &App, t: &Row) -> Result<Option<(Row, Row)>> {
    let mut t = t.clone();
    for _ in 0..64 {
        if !crate::stack::head(&t) {
            break;
        }
        let Some(p) = crate::stack::parent(app, &t)? else { break };
        if crate::stack_drop::dropped(&t) {
            return Ok(Some((t, p)));
        }
        t = p;
    }
    Ok(None)
}

/// Done and not failed, and its work is on the base branch: its PR merged (with its stack, for a head
/// merge), it landed another way, or it ships no PR.
pub fn merged(app: &App, other: Option<&Row>) -> Result<bool> {
    let Some(o) = other.filter(|o| ready(Some(o))) else { return Ok(false) };
    if landed(o).is_some() {
        return Ok(true);
    }
    if pr_merged(o) {
        return stack_landed(app, o);
    }
    if o.i("pr_num").is_some() {
        return Ok(false);
    }
    Ok(has(o.s("no_pr")) || !crate::projects::task_ships_pr(app, o)?)
}

/// Whether `t` can go on with task `n`'s work: done, or merged when `t` waits for its PR to merge.
pub fn ready_for(app: &App, t: &Row, n: i64, other: Option<&Row>) -> Result<bool> {
    if merged_ids(t).contains(&n) {
        merged(app, other)
    } else {
        Ok(ready(other))
    }
}

pub fn blocker(app: &App, t: &Row) -> Result<Option<String>> {
    for n in deps(t) {
        let other = board::find_task(app, Some(n))?;
        let Some(other) = other else { continue };
        if !ready_for(app, t, n, Some(&other))? {
            return blocker_reason(app, t, &other).map(Some);
        }
    }
    Ok(None)
}

/// Why unfinished `other` holds `t` back.
fn blocker_reason(app: &App, t: &Row, other: &Row) -> Result<String> {
    let n = other.id();
    let who = label(app, other)?;
    if crate::human::is(other) && other.s("status") != Some("done") {
        return Ok(format!("Waits for you to do {who}"));
    }
    let pr = other.i("pr_num").map(|p| format!("PR #{p}"));
    let dropped = if pr_merged(other) { dropped_in(app, other)? } else { None };
    Ok(match other.s("status") {
        Some("done") if !other.b("failed") => match pr {
            Some(pr) if dropped.is_some() => {
                let (d, into) = dropped.unwrap();
                format!(
                    "Blocked by {who}: {} merged into {}'s branch, but a push to that branch dropped its commits, so its work isn't on the main branch",
                    if d.id() == other.id() { format!("its {pr}") } else { format!("{}'s PR #{}", rf("task", d.id()), d.i0("pr_num")) },
                    rf("task", into.id())
                )
            }
            Some(pr) if pr_merged(other) => match stack_bottom(app, other)? {
                Some(bt) => format!(
                    "Blocked by {who}: its {pr} merged into {}'s branch, and reaches the main branch once {}'s{} merges",
                    rf("task", bt.id()),
                    rf("task", bt.id()),
                    bt.i("pr_num").map(|n| format!(" PR #{n}")).unwrap_or_else(|| " PR".into())
                ),
                None => format!("Blocked by {who} until {pr} merges"),
            },
            Some(pr) if pr_declined(other) && ids(t).contains(&n) => {
                let r = rf("task", n);
                format!(
                    "Blocked by {who}, whose {pr} was declined, so its work isn't merged. If it landed another way: tb task set {r} --landed <commit>. To go on without it: tb wait-for --drop {r} --task {}",
                    rf("task", t.id())
                )
            }
            Some(pr) if pr_declined(other) => format!("Blocked by {who}, whose {pr} was declined, so its work isn't merged"),
            Some(pr) => format!("Blocked by {who} until {pr} merges"),
            None if has(other.s("pr_url")) => format!("Blocked by {who} until its PR merges"),
            None if ids(t).contains(&n) => {
                let r = rf("task", n);
                format!(
                    "Blocked by {who}, which finished with no PR linked, so no merge is coming. If its work went through another PR: tb task set {r} --pr-link <link>. \
                     If it landed another way: tb task set {r} --landed <commit>. To go on without it: tb wait-for --drop {r} --task {}",
                    rf("task", t.id())
                )
            }
            None => format!("Blocked by {who}, which finished with no PR linked, so no merge is coming"),
        },
        Some("done") =>format!("Blocked by {who}, which failed. It starts once {} is done", rf("task", n)),
        Some("planned") => format!("Blocked by {who}, which isn't queued yet"),
        _ => format!("Blocked by {who}"),
    })
}

/// Whether `t` waits for a Start on the board: its pickup is manual and it isn't in a goal that was run. A
/// running goal starts its tasks itself (its pause still holds them); a task on a terminal's line waits there.
pub fn waits_for_start(app: &App, t: &Row) -> Result<bool> {
    if t.s("pickup") != Some("manual") {
        return Ok(false);
    }
    if has(t.s("line_session")) {
        return Ok(true);
    }
    let goal = board::find_goal(app, t.i("goal_id"))?;
    Ok(!goal.is_some_and(|g| has(g.s("ran_at")) && !g.b("archived")))
}

/// The line a queued card shows when something holds it back.
pub fn waiting_line(app: &App, t: &Row) -> Result<Value> {
    if crate::scheduled::waiting(t) {
        return Ok(json!(crate::scheduled::line(&t.st("start_at"))));
    }
    if t.i("start_job").is_some() {
        let pending = board::live_start_job(app, t)?.filter(|j| j.s("state") == Some("pending"));
        let hold = match pending {
            Some(j) => crate::dispatch::start_hold(app, &j)?,
            None => crate::startwatch::waiting_line(app, t)?,
        };
        return Ok(hold.map(Value::String).unwrap_or(Value::Null));
    }
    if let Some(b) = blocker(app, t)? {
        return Ok(json!(b));
    }
    if let Some(why) = crate::jira::ticket_wait(app, t)? {
        return Ok(json!(why));
    }
    if has(t.s("line_session")) && crate::lines::held_by_clock(app, t)? {
        return Ok(json!(hours::blocker(app)));
    }
    if waits_for_start(app, t)? {
        return Ok(json!("Waits for you to press Start"));
    }
    if let Some(r) = t.s("retry_at").filter(|r| r > &now_iso().as_str()) {
        return Ok(json!(format!("Trying again at {}", local_clock(Some(r)))));
    }
    if let Some(g) = board::find_goal(app, t.i("goal_id"))? {
        if !hours::goal_open(app, Some(&g)) {
            return Ok(json!(hours::blocker(app)));
        }
        if let Some(why) = crate::runner::goal_blocker(app, t, &g)? {
            return Ok(json!(why));
        }
    } else if let Some(why) = hours::blocker(app) {
        return Ok(json!(why));
    }
    if let Some(why) = crate::locks::blocker(app, t)? {
        return Ok(json!(why));
    }
    if let Some(why) = crate::runner::slot_hold(app, t)? {
        return Ok(json!(why));
    }
    Ok(crate::devices::blocker(app, t)?.map(Value::String).unwrap_or(Value::Null))
}

pub fn blocked_by(app: &App, t: &Row) -> Result<Vec<Value>> {
    if !board::is_blocked(app, t)? {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for n in deps(t) {
        if let Some(o) = board::find_task(app, Some(n))? {
            if !ready_for(app, t, n, Some(&o))? {
                let mut card = board::task_card(app, &o)?;
                card["why"] = json!(blocker_reason(app, t, &o)?);
                out.push(card);
            }
        }
    }
    Ok(out)
}

pub fn waiting_on(app: &App, t: &Row) -> Result<Vec<Row>> {
    app.db.q(
        "SELECT * FROM tasks WHERE status != 'done' AND id != ? AND (pr_after = ? OR (waits_for IS NOT NULL \
         AND EXISTS (SELECT 1 FROM json_each(tasks.waits_for) WHERE value = ?))) ORDER BY id",
        p![t.id(), t.id(), t.id()],
    )
}

pub fn branch_of(t: &Row) -> Option<String> {
    board::task_context(t)
        .get("where")
        .and_then(|w| w.get("branch"))
        .and_then(|b| b.as_str())
        .filter(|b| real_branch(b))
        .map(|b| b.to_string())
}

/// A branch name, not a detached checkout's `HEAD`.
fn real_branch(b: &str) -> bool {
    !b.is_empty() && b != "HEAD"
}

/// What to replay onto when `other` moves: a stacked PR's own base (the branch it merges into), else
/// `other`'s branch.
fn moved_onto(t: &Row, other: &Row) -> Option<String> {
    let stacked_base = || {
        (crate::stack::parent_id(t) == Some(other.id()))
            .then(|| jloads_obj(t.s("pr_flow")).get("rec").and_then(|r| r["base"].as_str()).map(|b| b.to_string()))
            .flatten()
    };
    stacked_base().filter(|b| real_branch(b)).or_else(|| crate::stack::branch(other).filter(|b| real_branch(b)))
}

fn git_head(path: Option<&str>, branch: Option<&str>) -> Option<String> {
    let (path, branch) = (path?, branch?);
    if !std::path::Path::new(path).is_dir() {
        return None;
    }
    let git = crate::proc::which("git")?;
    let args: Vec<String> = vec!["-C".into(), path.into(), "rev-parse".into(), "--verify".into(), "-q".into(), format!("refs/heads/{branch}^{{commit}}")];
    let out = crate::proc::run(&git, &args, None, 5.0).ok()?;
    if out.code != Some(0) {
        return None;
    }
    Some(out.stdout.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn head_of(t: &Row) -> Option<String> {
    let flow = jloads_obj(t.s("pr_flow"));
    if let Some(h) = flow.get("head").and_then(|v| v.as_str()) {
        if t.s("pr_state").unwrap_or("OPEN").eq_ignore_ascii_case("OPEN") {
            return Some(h.to_string());
        }
    }
    let ctx = board::task_context(t);
    let worktree = ctx.get("where").and_then(|w| w.get("worktree")).and_then(|v| v.as_str()).map(|s| s.to_string());
    git_head(worktree.as_deref().or(t.s("repo_path")), branch_of(t).as_deref())
        .or_else(|| flow.get("head").and_then(|v| v.as_str()).map(|s| s.to_string()))
}

fn where_it_is(app: &App, other: &Row) -> Result<String> {
    let branch = branch_of(other);
    let mut bits = vec![format!("{} “{}”", label(app, other)?, short(&other.st("title"), 60))];
    let merged = on_main(app, other)?;
    if let Some(c) = landed(other) {
        bits.push(format!("landed on the main branch in {}, outside its PR", &c[..c.len().min(12)]));
    } else if merged {
        bits.push(format!("is merged (PR #{}), so its work is on the main branch", other.i0("pr_num")));
    } else if pr_merged(other) {
        let into = crate::stack::parent(app, other)?;
        bits.push(format!(
            "is merged (PR #{}) into {}'s branch {}, not the main branch yet",
            other.i0("pr_num"),
            into.as_ref().map(|p| rf("task", p.id())).unwrap_or_else(|| "its parent".into()),
            into.as_ref().and_then(crate::stack::branch).unwrap_or_else(|| "its parent's branch".into())
        ));
    } else if other.i("pr_num").is_some() {
        bits.push(format!(
            "is in PR #{} ({}) on branch {}",
            other.i0("pr_num"),
            other.st("pr_url"),
            branch.as_deref().unwrap_or("its branch")
        ));
    } else if let Some(b) = &branch {
        bits.push(format!("is on branch {b}"));
    } else {
        bits.push("is done; its branch isn't known, so look for it with git branch -a or its log".into());
    }
    if let Some(h) = head_of(other) {
        if !merged {
            bits.push(format!("at {}", &h[..h.len().min(12)]));
        }
    }
    Ok(bits.join(" "))
}

/// Where another project's task's work is, for a task that waits for it.
fn elsewhere(app: &App, other: &Row) -> Result<String> {
    let mut line = format!("{} “{}” in {}", label(app, other)?, short(&other.st("title"), 60), other.st("project"));
    if let Some(c) = landed(other) {
        line += &format!(" landed on the main branch in {}, outside its PR", &c[..c.len().min(12)]);
    } else if on_main(app, other)? {
        line += &format!(" is merged (PR #{} {})", other.i0("pr_num"), other.st("pr_url"));
    } else if other.i("pr_num").is_some() {
        line += &format!(" is in PR #{} ({}), not merged yet", other.i0("pr_num"), other.st("pr_url"));
    } else {
        line += " is done";
    }
    if let Some(s) = other.s("summary").filter(|s| !s.is_empty()) {
        line += &format!(": {}", short(s, 400));
    }
    Ok(line)
}

pub fn bring_in_text(app: &App, t: &Row) -> Result<String> {
    let (mut lines, mut away, mut owner) = (vec![], vec![], vec![]);
    let mut owner_all_done = true;
    let shared = crate::samepr::shared_ids(app, t)?;
    for n in deps(t) {
        if shared.contains(&n) {
            // `samepr::handoff_line` says where the shared branch is and how this task's work reaches it.
            continue;
        }
        let other = board::find_task(app, Some(n))?;
        if ready_for(app, t, n, other.as_ref())? {
            let o = other.as_ref().unwrap();
            if crate::stack::parent_id(t) == Some(n) && !crate::stack::merged(o) {
                // `stack::handoff_line` says where its branch is and where this task's PR goes.
                continue;
            }
            if crate::human::is(o) {
                owner.push(crate::human::done_line(app, o));
                owner_all_done &= !crate::human::answered(o);
            } else if o.s("project") == t.s("project") {
                lines.push(format!("- {}", where_it_is(app, o)?));
            } else {
                away.push(format!("- {}", elsewhere(app, o)?));
            }
        }
    }
    let mut out = vec![];
    if !owner.is_empty() {
        out.push(if owner_all_done {
            format!("This task waited for {} to do something only they can, and it's done:", app.cfg.owner)
        } else {
            format!("This task waited for {} to do something only they can. Where that stands:", app.cfg.owner)
        });
        out.extend(owner);
    }
    if !away.is_empty() {
        out.push("This task needs work from another project, and it's ready:".to_string());
        out.extend(away);
        out.push(
            "It lives in that project's repo, not this one, so there's nothing to rebase: pick it up the way this \
             project uses that one (update the dependency, rebuild or reinstall it), then build on it."
                .to_string(),
        );
    }
    if lines.is_empty() {
        return Ok(out.join("\n"));
    }
    out.push("This task needs work from another task, and it's ready:".to_string());
    out.extend(lines);
    let pr_first = if crate::projects::task_ships_pr(app, t)? { " Say in the PR description that it needs that PR first." } else { "" };
    out.push(format!(
        "Bring it in with git, not by asking {}: git fetch origin, then rebase this task's branch so it sits on top \
         of that work. When it isn't merged yet, rebase onto its branch (git rebase origin/<its branch>), or with a \
         base of your own already, replay just your commits on top: git rebase --onto origin/<its branch> <your base> \
         <your branch>. Rebase, never merge.{pr_first}",
        app.cfg.owner
    ));
    Ok(out.join("\n"))
}

pub fn park(app: &App, t: &Row, wanted: &str, who: &str, why: &str) -> Result<()> {
    let mut ctx = board::task_context(t);
    ctx.insert("parked".into(), json!({"at": now_iso(), "session": t.v("session_id"), "why": why}));
    app.db.x(
        "UPDATE jobs SET state = 'expired', result = ?, updated_at = ? WHERE task_id = ? AND kind = 'agent' \
         AND purpose = 'start' AND state IN ('pending', 'running')",
        p![jdumps(&json!({"cancelled": "waits"})), now_iso(), t.id()],
    )?;
    board::save_context(app, t.id(), &ctx, false)?;
    let names = jloads_arr(Some(wanted)).iter().filter_map(|v| v.as_i64()).map(|n| rf("task", n)).collect::<Vec<_>>().join(", ");
    let pickup = if matches!(t.s("pickup"), Some("manual") | Some("attach")) { "new".to_string() } else { t.st("pickup") };
    board::update_task(
        app,
        t.id(),
        fields!["waits_for" => wanted, "status" => "queued", "needs_reason" => null, "question" => null,
                "session_id" => null, "start_job" => null, "lost" => 0, "pickup_session" => null, "pickup" => pickup,
                "latest" => format!("Waiting for {names}; it starts again by itself.")],
    )?;
    board::log_event(
        app,
        t.id(),
        who,
        "status",
        &format!(
            "Waits for {names}{}. Back in the queue; it carries on in this conversation once that's done",
            if why.is_empty() { String::new() } else { format!(": {why}") }
        ),
    )?;
    Ok(())
}

pub fn parked(t: &Row) -> Option<Row> {
    board::task_context(t).get("parked").and_then(|v| v.as_object()).cloned()
}

/// What a task that can go on now is told about the work it builds on: the PR it stacks on, then the
/// rest it waited for.
pub fn ready_text(app: &App, t: &Row) -> Result<String> {
    let stack = crate::stack::handoff_line(app, t, &app.cfg.pr_body.remote)?;
    let shared = crate::samepr::handoff_line(app, t, &app.cfg.pr_body.remote)?.filter(|_| crate::samepr::anchor_id(t).is_some());
    let text = bring_in_text(app, t)?;
    Ok(stack.into_iter().chain(shared).chain(Some(text)).filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n"))
}

pub fn resume_prompt(app: &App, t: &Row) -> Result<String> {
    let tb = board::tb_cmd(app);
    let r = rf("task", t.id());
    let text = ready_text(app, t)?;
    Ok([
        format!("[task-board:{r}] What this task was waiting for is ready, so it carries on here."),
        text,
        format!("Then carry on with the task from where you stopped, and finish with {tb} submit as usual."),
    ]
    .into_iter()
    .filter(|x| !x.is_empty())
    .collect::<Vec<_>>()
    .join("\n"))
}

pub fn started(app: &App, t: &Row) -> Result<()> {
    stack_on_open(app, t)?;
    let mut ctx = board::task_context(t);
    if ctx.remove("parked").is_some() {
        board::save_context(app, t.id(), &ctx, false)?;
    }
    Ok(())
}

/// Parked tasks whose old terminal is still open and idle, to close.
pub fn to_close(app: &App) -> Result<Vec<(Row, Row, String)>> {
    let mut out = vec![];
    for t in app.db.q(
        "SELECT * FROM tasks WHERE status = 'queued' AND session_id IS NULL AND line_session IS NULL \
         AND json_extract(context, '$.parked.session') IS NOT NULL",
        p![],
    )? {
        let Some(p) = parked(&t) else { continue };
        let Some(s) = board::get_session(app, p.s("session"))? else { continue };
        if s.s("status") == Some("gone") || crate::lines::busy(app, &s.st("id"))? {
            continue;
        }
        let at = p.st("at");
        out.push((t, s, at));
    }
    Ok(out)
}

/// Tells a live task (or wakes a done task's PR) when work it builds on moves or merges.
pub fn follow_ups(app: &App) -> Result<i64> {
    let mut sent = 0;
    for t in app.db.q("SELECT * FROM tasks WHERE waits_for IS NOT NULL OR pr_after IS NOT NULL", p![])? {
        let live = matches!(t.s("status"), Some("working") | Some("needs")) && has(t.s("session_id"));
        let pr_open = t.s("status") == Some("done") && board::pr_still_open(&t);
        if !(live || pr_open) {
            continue;
        }
        let flow = jloads_obj(t.s("pr_flow"));
        let seen = flow.get(FOLLOW).and_then(|v| v.as_object()).cloned().unwrap_or_default();
        let mut changes = Row::new();
        let mut notes = vec![];
        let mut diverged = vec![];
        let mut caught_up = vec![];
        let mut held = None;
        for n in deps(&t) {
            let other = board::find_task(app, Some(n))?;
            if !ready(other.as_ref()) {
                continue;
            }
            let other = other.unwrap();
            let mut now = json!({"head": head_of(&other), "merged": landed(&other).is_some() || (other.st("pr_state").eq_ignore_ascii_case("MERGED") && stack_landed(app, &other)?)});
            let key = n.to_string();
            let Some(before) = seen.get(&key) else {
                changes.insert(key, now);
                continue;
            };
            if (before["head"] == now["head"] && before["merged"] == now["merged"]) || (now["head"].is_null() && now["merged"] == false) {
                continue;
            }
            if *held.get_or_insert(stack_base_held(app, &t)?) {
                continue;
            }
            let tips = earlier_tips(before);
            match follow_line(app, &t, &other, before, &now, &tips)? {
                Follow::Tell(line) => {
                    notes.push(line);
                    if before["diverged"] == true {
                        caught_up.push(other.clone());
                    }
                }
                Follow::Diverged => {
                    if before["diverged"] != true {
                        diverged.push(other.clone());
                    }
                    now["diverged"] = json!(true);
                }
                Follow::Quiet => {}
                Follow::Kept => {
                    if before["diverged"] == true {
                        caught_up.push(other.clone());
                    }
                    board::log_event(
                        app,
                        t.id(),
                        board::BOARD,
                        "note",
                        &format!("{} merged and this task's branch already holds it, so it wasn't asked to rebase", rf("task", other.id())),
                    )?;
                }
                Follow::NotYet => {
                    let seen = before.get("merge_seen").filter(|v| v.is_string()).cloned().unwrap_or_else(|| json!(now_iso()));
                    now = before.clone();
                    now["merge_seen"] = seen;
                }
            }
            now["tips"] = json!(tips);
            changes.insert(key, now);
        }
        if changes.is_empty() {
            continue;
        }
        if !notes.is_empty() {
            let mut lines = vec![format!("[task-board:{}] Work this task builds on has moved:", rf("task", t.id()))];
            lines.extend(notes.iter().cloned());
            lines.push(format!(
                "Rebase, run the tests covering your change (not the whole suite), and push with {} if the branch was pushed.{} Don't ask {}; this is routine.{}",
                prflow::FORCE_PUSH,
                prflow::PUSH_REFUSED,
                app.cfg.owner,
                prflow::KEEP_BASE
            ));
            let text = lines.join("\n");
            if live {
                deliver::add(app, "follow", &text, t.id(), None, None)?;
            } else if prflow::waking(app, &t)? || !hours::goal_open(app, board::find_goal(app, t.i("goal_id"))?.as_ref()) || prflow::goal_paused(app, &t)? {
                continue;
            } else if prflow::follow_wake(app, &t, &text)?.is_none() {
                // No slot or a visit under way: left unrecorded, so the next poll wakes it.
                continue;
            }
            board::log_event(
                app,
                t.id(),
                board::BOARD,
                "handoff",
                &format!("Told it to rebase: {}", notes.iter().map(|x| short(x, 120)).collect::<Vec<_>>().join("; ")),
            )?;
            sent += 1;
        }
        for other in &caught_up {
            crate::dispatch::clear_alert_key(app, &diverged_key(&t, other))?;
        }
        for other in &diverged {
            flag_diverged(app, &t, other)?;
        }
        let mut merged = seen.clone();
        for (k, v) in changes {
            merged.insert(k, v);
        }
        prflow::merge_flow(app, t.id(), vec![(FOLLOW, Value::Object(merged))])?;
    }
    Ok(sent)
}

/// A head-merge child still stacks on the task: rebasing its branch now would break that child's PR,
/// so a move it builds on is left unrecorded until the stack has merged into it.
fn stack_base_held(app: &App, t: &Row) -> Result<bool> {
    Ok(crate::stack::children(app, t.id())?.iter().any(crate::stack::head))
}

/// How many of a dependency's earlier heads the board keeps, to find the one a task is built on
/// after it missed a move.
const KEPT_TIPS: usize = 20;

/// The dependency's heads the board saw before `before`'s, newest first: `before`'s head and the
/// tips recorded with it.
fn earlier_tips(before: &Value) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let older = before["tips"].as_array().into_iter().flatten().filter_map(|v| v.as_str());
    for sha in before["head"].as_str().into_iter().chain(older) {
        if !sha.is_empty() && !out.iter().any(|s| s == sha) && out.len() < KEPT_TIPS {
            out.push(sha.to_string());
        }
    }
    out
}

/// The first of `shas` that git, in the task's checkout, finds on the task's branch (locally or at
/// origin). None when there's no checkout or branch to ask; Some(None) when none of them is on it.
fn first_on_branch(t: &Row, shas: &[String]) -> Option<Option<String>> {
    let ok = git_in(t)?;
    let branch = crate::stack::branch(t).filter(|b| real_branch(b))?;
    let refs: Vec<String> = [format!("refs/heads/{branch}"), format!("refs/remotes/origin/{branch}")]
        .into_iter()
        .filter(|r| ok(&["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")]))
        .collect();
    if refs.is_empty() {
        return None;
    }
    Some(shas.iter().find(|sha| refs.iter().any(|r| ok(&["merge-base", "--is-ancestor", sha, r]))).cloned())
}

/// Runs git in the task's checkout (its worktree, else its repo), saying whether each call exited 0.
/// None when there's no checkout or no git.
fn git_in(t: &Row) -> Option<impl Fn(&[&str]) -> bool> {
    let ctx = board::task_context(t);
    let worktree = ctx.get("where").and_then(|w| w.get("worktree")).and_then(|v| v.as_str());
    let dir = [worktree, t.s("repo_path")].into_iter().flatten().find(|d| std::path::Path::new(d).is_dir())?.to_string();
    let git = crate::proc::which("git")?;
    Some(move |args: &[&str]| {
        let mut all: Vec<String> = vec!["-C".into(), dir.clone()];
        all.extend(args.iter().map(|a| a.to_string()));
        crate::proc::run(&git, &all, None, 5.0).ok().and_then(|o| o.code) == Some(0)
    })
}

/// How long a merge the task's branch holds may wait for origin's base to show it (the board fetches
/// each repo every few minutes, never while holding the database) before the task is told to rebase.
const MERGE_SYNC_SECS: f64 = 900.0;

/// Whether a dependency that merged with its head at `head` leaves the task's branch as it should be:
/// Some(true) when the branch (locally or at origin) holds that head and so does origin's copy of the
/// branch it merged into, as after a merge commit; Some(false) when the branch holds it but origin's base
/// doesn't show it, after a squash or rebase merge or before the merge was fetched; None when the branch
/// lacks it or git can't say.
fn merge_held(t: &Row, other: &Row, head: &str) -> Option<bool> {
    if head.is_empty() {
        return None;
    }
    first_on_branch(t, &[head.to_string()])??;
    let rec_base = jloads_obj(other.s("pr_flow")).get("rec").and_then(|r| r["base"].as_str()).filter(|b| real_branch(b)).map(|b| b.to_string());
    let base = rec_base.or_else(|| crate::steps::default_base(&t.st("repo_path")))?;
    let ok = git_in(t)?;
    Some(ok(&["merge-base", "--is-ancestor", head, &format!("refs/remotes/origin/{base}")]))
}

/// What a dependency's change asks of the task.
enum Follow {
    /// Nothing to tell it.
    Quiet,
    /// A line for its rebase prompt.
    Tell(String),
    /// Its branch holds none of the dependency's heads the board saw, so there's no commit to replay from.
    Diverged,
    /// The dependency merged and the task's branch already holds what merged, so (unless the rebase
    /// policy is `moved`) a rebase would only rewrite its commits and start its PR's builds again.
    Kept,
    /// The dependency merged and the task's branch holds its head, but origin's base doesn't show it yet:
    /// left unrecorded as merged, to look again once the repo is fetched.
    NotYet,
}

/// What to tell the task about a dependency's change: nothing when its head didn't move and it didn't
/// newly merge. The rebase replays from the newest of the dependency's heads the task's branch holds
/// (`tips`, newest first), so a task that missed a move is still told how to catch up; when its branch
/// holds none of them, it has diverged from the dependency.
fn follow_line(app: &App, t: &Row, other: &Row, before: &Value, now: &Value, tips: &[String]) -> Result<Follow> {
    let newly_merged = now["merged"] == true && before["merged"] != true;
    let (was, is) = (before["head"].as_str().unwrap_or(""), now["head"].as_str().unwrap_or(""));
    if !newly_merged && (is.is_empty() || was == is) {
        return Ok(Follow::Quiet);
    }
    if newly_merged && prflow::rebase_policy(app, t) != crate::config::RebasePolicy::Moved {
        let waited_out = before["merge_seen"].as_str().and_then(parse_iso).is_some_and(|at| now_ts() - at >= MERGE_SYNC_SECS);
        match merge_held(t, other, is) {
            Some(true) => return Ok(Follow::Kept),
            Some(false) if !waited_out => return Ok(Follow::NotYet),
            _ => {}
        }
    }
    let base =match (!was.is_empty()).then(|| first_on_branch(t, tips)).flatten() {
        Some(None) => return Ok(Follow::Diverged),
        Some(Some(found)) => found,
        None => was.to_string(),
    };
    let branch = moved_onto(t, other).unwrap_or_else(|| "<its branch>".into());
    let old = short_sha(&base);
    let old = if old.is_empty() { "<its old last commit>".to_string() } else { old };
    let missed = if base != was { format!(" Your branch is built on its older tip {old}, not {}.", short_sha(was)) } else { String::new() };
    let lbl = label(app, other)?;
    if newly_merged {
        return Ok(Follow::Tell(format!(
            "- {lbl} was merged.{missed} Drop its commits from your branch and keep only yours: git fetch origin && \
             git rebase --onto origin/<your base, usually main> {old} <your branch>."
        )));
    }
    let new = short_sha(is);
    Ok(Follow::Tell(format!(
        "- {lbl}'s branch {branch} moved from {old} to {new}.{missed} Replay your commits on the new tip: \
         git fetch origin && git rebase --onto origin/{branch} {old} <your branch>."
    )))
}

fn diverged_key(t: &Row, other: &Row) -> String {
    format!("diverged:{}:{}", rf("task", t.id()), rf("task", other.id()))
}

/// Tells the owner, once, that the task's branch holds none of the heads the board saw of a task it
/// builds on, so the board can't say what to rebase from.
fn flag_diverged(app: &App, t: &Row, other: &Row) -> Result<()> {
    let (r, o) = (rf("task", t.id()), rf("task", other.id()));
    let onto = moved_onto(t, other).map(|b| format!("origin/{b}")).unwrap_or_else(|| format!("{o}'s branch"));
    let detail = format!(
        "Its branch has none of the versions of {o}'s branch the board has seen, so it can't be told what to rebase from. \
         Rebuild it on {onto}, keeping only its own commits."
    );
    board::log_event(app, t.id(), board::BOARD, "note", &format!("Diverged from {o}: none of its earlier last commits are on this task's branch"))?;
    let fields = json!({"title": t.st("title"), "detail": detail});
    crate::dispatch::add_alert_keyed_with(app, &format!("{r}: {}. {detail}", t.st("title")), Some(t.id()), t.i("goal_id"), &diverged_key(t, other), fields)
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

/// Queued tasks that hold up others: each one in the queue with nothing on it for a day, that a queued
/// task waits for or a head-merge parent's PR holds on, raises a `stuck:T<n>` alert naming the chain
/// ("T1 waits on T2, T2 waits on T3, T3 is queued"). A wait written only in a task's detail can
/// leave a stack like that standing for days, since the board sees no wait to hold it. Each stuck
/// spell is raised once, and its alert comes down once nothing waits on the task.
const STUCK_PREFIX: &str = "stuck:";
const STUCK_RAISED: &str = "stuck_raised";
const STUCK_AFTER_SECS: f64 = 24.0 * 3600.0;
const IDLE_QUEUED: &str = "SELECT t.* FROM tasks t LEFT JOIN goals g ON g.id = t.goal_id WHERE t.status = 'queued' \
     AND COALESCE(g.paused, 0) = 0 AND COALESCE(g.deprioritized, 0) = 0 AND COALESCE(g.archived, 0) = 0";

fn stuck_key(id: i64) -> String {
    format!("{STUCK_PREFIX}{}", rf("task", id))
}

/// When someone last did anything with the task: its newest event not the board's own, else when it was made.
fn idle_since(app: &App, t: &Row) -> Result<Option<f64>> {
    let at = app.db.val("SELECT MAX(at) FROM events WHERE task_id = ? AND kind <> 'release' AND who <> ?", p![t.id(), board::BOARD])?;
    Ok(at.as_str().or(t.s("created_at")).or(t.s("updated_at")).and_then(parse_iso))
}

/// The tasks `y` holds up: queued tasks that wait for it or stack on it and can't go on without it, and
/// the done task a head-merge `y` goes into, whose open PR holds until `y`'s merges.
fn held_by(app: &App, y: &Row) -> Result<Vec<Row>> {
    let mut out = vec![];
    for w in waiting_on(app, y)? {
        if w.s("status") == Some("queued") && !ready_for(app, &w, y.id(), Some(y))? {
            out.push(w);
        }
    }
    if crate::stack::head(y) && !pr_merged(y) {
        if let Some(p) = crate::stack::parent(app, y)?.filter(|p| p.s("status") == Some("done") && board::pr_still_open(p)) {
            out.push(p);
        }
    }
    Ok(out)
}

/// Each (waiter, what it waits on) pair above `q`, nearest first.
fn held_chain(app: &App, q: &Row) -> Result<Vec<(i64, i64)>> {
    let (mut edges, mut seen, mut todo) = (vec![], vec![q.id()], vec![q.clone()]);
    let mut i = 0;
    while i < todo.len() && seen.len() < 64 {
        let y = todo[i].clone();
        i += 1;
        for w in held_by(app, &y)? {
            edges.push((w.id(), y.id()));
            if !seen.contains(&w.id()) {
                seen.push(w.id());
                todo.push(w);
            }
        }
    }
    Ok(edges)
}

/// "T1 waits on T2, T2 waits on T3, T3 is queued", from the top of the chain down.
fn chain_line(q: i64, edges: &[(i64, i64)]) -> String {
    let mut bits: Vec<String> = edges.iter().rev().map(|(w, y)| format!("{} waits on {}", rf("task", *w), rf("task", *y))).collect();
    bits.push(format!("{} is queued", rf("task", q)));
    bits.join(", ")
}

/// A queued task that can start, isn't set to start later and isn't the owner's to do: the bottom of a chain.
fn stuck_candidate(app: &App, q: &Row) -> Result<bool> {
    Ok(!crate::human::is(q) && !crate::scheduled::waiting(q) && blocker(app, q)?.is_none())
}

/// Raises an alert for each queued task that has held up others for a day, and takes down the ones
/// whose task no longer does. The number raised.
pub fn stuck_stacks(app: &App) -> Result<i64> {
    let now = now_ts();
    let before = jloads_obj(crate::reqcache::setting(app, STUCK_RAISED).ok().flatten().as_deref());
    let up = crate::dispatch::alerts(app);
    let (mut raised, mut stuck, mut sent) = (Row::new(), vec![], 0);
    for q in app.db.q(IDLE_QUEUED, p![])? {
        let Some(since) = idle_since(app, &q)?.filter(|s| now - s >= STUCK_AFTER_SECS) else { continue };
        if !stuck_candidate(app, &q)? {
            continue;
        }
        let edges = held_chain(app, &q)?;
        if edges.is_empty() {
            continue;
        }
        let key = stuck_key(q.id());
        stuck.push(key.clone());
        let r = rf("task", q.id());
        let spell = json!(iso(since));
        let shown = up.iter().any(|a| a["key"] == key);
        if !shown && before.get(&r) != Some(&spell) {
            raise_stuck(app, &q, since, &chain_line(q.id(), &edges), &key)?;
            sent += 1;
        }
        raised.insert(r, spell);
    }
    for a in &up {
        if let Some(k) = a["key"].as_str().filter(|k| k.starts_with(STUCK_PREFIX) && !stuck.iter().any(|s| s == k)) {
            crate::dispatch::clear_alert_key(app, k)?;
        }
    }
    if raised != before {
        crate::reqcache::forget_setting(STUCK_RAISED);
        app.db.set_setting(STUCK_RAISED, Some(&jdumps(&Value::Object(raised))))?;
    }
    Ok(sent)
}

fn raise_stuck(app: &App, q: &Row, since: f64, chain: &str, key: &str) -> Result<()> {
    let r = rf("task", q.id());
    let day = local_dt(since).format("%b %-d");
    let detail = format!("Queued with no update since {day}, and other work can't move until it does: {chain}.");
    let text = format!(
        "{r}: {}. {detail} Start {r}, or if its detail says to wait for one of these, settle that wait so the chain can move.",
        q.st("title")
    );
    let fields = json!({"title": q.st("title"), "detail": detail});
    board::log_event(app, q.id(), board::BOARD, "note", &format!("Holds up a chain: {chain}"))?;
    crate::dispatch::add_alert_keyed_with(app, &text, Some(q.id()), q.i("goal_id"), key, fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::fields;

    const OLD: &str = "2026-01-01T12:00:00Z";

    fn app(dir: &std::path::Path) -> std::sync::Arc<App> {
        App::for_tests(Config::for_tests(dir))
    }

    fn task(app: &App, f: Vec<(&str, Value)>) -> i64 {
        let mut all = fields!["title" => "Fix the form", "created_at" => OLD, "updated_at" => OLD];
        all.extend(f);
        let id = app.db.insert("tasks", all).unwrap();
        app.db.insert("events", fields!["task_id" => id, "at" => OLD, "who" => "Terminal", "kind" => "status", "text" => "x"]).unwrap();
        id
    }

    fn stuck_alerts(app: &App) -> Vec<Value> {
        crate::dispatch::alerts(app).into_iter().filter(|a| a["key"].as_str().is_some_and(|k| k.starts_with(STUCK_PREFIX))).collect()
    }

    /// The reported stack: A's PR holds for B to merge into it, B's for C, and C sits in the queue.
    fn head_stack(app: &App) -> (i64, i64, i64) {
        let a = task(app, fields!["status" => "done", "pr_num" => 1, "pr_state" => "OPEN", "pr_phase" => "stack"]);
        let b = task(app, fields!["status" => "done", "pr_num" => 2, "pr_state" => "OPEN", "pr_phase" => "stack", "pr_after" => a, "stack_merge" => "head"]);
        let c = task(app, fields!["status" => "queued", "pr_after" => b, "stack_merge" => "head", "detail" => "Don't start until A has merged"]);
        (a, b, c)
    }

    #[test]
    fn a_ref_is_named_only_as_a_whole_word() {
        assert!(names("Blocks zonai T12", "T12"));
        assert!(names("report the SHA on T12's PR", "T12"));
        assert!(names("(T12)", "T12"));
        assert!(!names("Blocks T120", "T12"));
        assert!(!names("see AT12", "T12"));
        assert!(names("see T120 and T12.", "T12"));
    }

    #[test]
    fn a_queued_task_holding_a_head_merge_stack_names_the_chain() {
        let d = tempfile::tempdir().unwrap();
        let app = app(d.path());
        let (a, b, c) = head_stack(&app);
        assert_eq!(stuck_stacks(&app).unwrap(), 1);
        let up = stuck_alerts(&app);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0]["task_id"].as_i64(), Some(c));
        let (a, b, c) = (rf("task", a), rf("task", b), rf("task", c));
        let chain = format!("{a} waits on {b}, {b} waits on {c}, {c} is queued");
        assert!(up[0]["detail"].as_str().unwrap().contains(&chain), "{up:?}");
        crate::dispatch::prune_alerts(&app).unwrap();
        assert_eq!(stuck_alerts(&app).len(), 1);
    }

    #[test]
    fn a_wait_for_target_left_in_the_queue_is_flagged() {
        let d = tempfile::tempdir().unwrap();
        let app = app(d.path());
        let target = task(&app, fields!["status" => "queued"]);
        let waiter = task(&app, fields!["status" => "queued", "waits_for" => format!("[{target}]")]);
        stuck_stacks(&app).unwrap();
        let up = stuck_alerts(&app);
        assert_eq!(up.len(), 1, "only the task at the bottom is flagged: {up:?}");
        assert_eq!(up[0]["task_id"].as_i64(), Some(target));
        let chain = format!("{} waits on {}, {} is queued", rf("task", waiter), rf("task", target), rf("task", target));
        assert!(up[0]["detail"].as_str().unwrap().contains(&chain), "{up:?}");
    }

    #[test]
    fn recently_queued_or_unneeded_tasks_stay_quiet() {
        let d = tempfile::tempdir().unwrap();
        let app = app(d.path());
        let fresh = task(&app, fields!["status" => "queued"]);
        app.db.insert("events", fields!["task_id" => fresh, "at" => now_iso(), "who" => "Terminal", "kind" => "status", "text" => "Queued"]).unwrap();
        task(&app, fields!["status" => "queued", "waits_for" => format!("[{fresh}]")]);
        task(&app, fields!["status" => "queued"]);
        assert_eq!(stuck_stacks(&app).unwrap(), 0);
        assert!(stuck_alerts(&app).is_empty());
    }

    #[test]
    fn a_paused_goal_holds_its_chain_on_purpose() {
        let d = tempfile::tempdir().unwrap();
        let app = app(d.path());
        let g = app.db.insert("goals", fields!["name" => "Paused", "paused" => 1]).unwrap();
        let target = task(&app, fields!["status" => "queued", "goal_id" => g]);
        task(&app, fields!["status" => "queued", "waits_for" => format!("[{target}]")]);
        assert_eq!(stuck_stacks(&app).unwrap(), 0);
    }

    #[test]
    fn it_is_raised_once_and_comes_down_when_nothing_waits() {
        let d = tempfile::tempdir().unwrap();
        let app = app(d.path());
        let target = task(&app, fields!["status" => "queued"]);
        let waiter = task(&app, fields!["status" => "queued", "waits_for" => format!("[{target}]")]);
        assert_eq!(stuck_stacks(&app).unwrap(), 1);
        crate::dispatch::clear_alert_key(&app, &stuck_key(target)).unwrap();
        assert_eq!(stuck_stacks(&app).unwrap(), 0, "a dismissed alert isn't raised again for the same spell");
        assert!(stuck_alerts(&app).is_empty());

        app.db.set_setting(STUCK_RAISED, None).unwrap();
        crate::reqcache::forget_setting(STUCK_RAISED);
        assert_eq!(stuck_stacks(&app).unwrap(), 1);
        board::update_task(&app, waiter, fields!["waits_for" => null]).unwrap();
        stuck_stacks(&app).unwrap();
        assert!(stuck_alerts(&app).is_empty(), "the alert comes down once nothing waits on it");
    }
}
