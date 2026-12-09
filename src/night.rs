use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Local};

use crate::agents::{self, Agent};
use crate::config::Config;
use crate::events::Log;
use crate::ideas::{self, Candidate};
use crate::limits::Matcher;
use crate::prompts;
use crate::report;
use crate::runner::{self, Outcome};
use crate::sources;
use crate::tasks::{self, Phase, Status, Task};
use crate::ui;
use crate::usage::{self, Usage};
use crate::util;

pub struct Options {
    pub prompt: Option<String>,
    pub wake: DateTime<Local>,
    pub only_agents: Option<Vec<String>>,
    pub dry_run: bool,
    pub out: PathBuf,
    pub max_tasks: usize,
    pub first_pick: usize,
    pub run_minutes: u64,
    pub retry_minutes: u64,
    pub picker: Option<String>,
    pub save_at: f64,
}

pub struct AgentState {
    pub agent: Agent,
    pub usage: Usage,
    pub blocked_until: Option<DateTime<Local>>,
    pub runs: u32,
    pub limits: u32,
    pub failures_in_row: u32,
    pub retired: bool,
    pub minutes: i64,
}

struct Shared {
    tasks: Vec<Task>,
    agents: Vec<AgentState>,
    candidates: Vec<Candidate>,
    refilling: bool,
    no_more_ideas: bool,
    start: DateTime<Local>,
}

fn refresh_report(shared: &Mutex<Shared>, night: &Path) {
    let s = shared.lock().unwrap_or_else(|e| e.into_inner());
    save(night, &s.tasks);
    if let Err(err) = report::write(night, &s.tasks, &s.agents, s.start, Local::now()) {
        eprintln!("sleepytoken: failed to write report: {err}");
    }
}

const PREFERENCE: &[&str] = &["claude", "codex", "gemini", "cursor", "copilot", "grok"];

pub use crate::usage::usage_line;

fn night_dir(out: &Path, date: &str) -> PathBuf {
    let mut dir = out.join(date);
    let mut n = 2;
    while dir.join("events.jsonl").exists() {
        dir = out.join(format!("{date}-{n}"));
        n += 1;
    }
    dir
}

fn keep_awake() {
    if cfg!(target_os = "macos") && util::which("caffeinate").is_some() {
        let _ = Command::new("caffeinate")
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn sleep_until(when: DateTime<Local>) {
    while Local::now() < when && !runner::stopped() {
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub use crate::tasks::{queue_path, take_queue};

pub fn run(cfg: &Config, opts: Options) -> Result<()> {
    let start = Local::now();
    if opts.wake <= start {
        bail!("the wake time has already passed");
    }
    let date = start.format("%Y-%m-%d").to_string();
    let night = night_dir(&opts.out, &date);
    std::fs::create_dir_all(&night)?;
    let log = Log::open(&night.join("events.jsonl"));
    log.emit(
        "start",
        "",
        "",
        &format!(
            "until {} · results in {} · Ctrl-C stops and still writes the report",
            opts.wake.format("%a %H:%M"),
            util::tilde(&night)
        ),
    );

    let every = agents::all(cfg);
    let mut runnable: Vec<Agent> = every.iter().filter(|a| a.path.is_some()).cloned().collect();
    if let Some(only) = &opts.only_agents {
        runnable.retain(|a| only.contains(&a.name));
    }
    if runnable.is_empty() {
        bail!(
            "no coding agent found on PATH (looked for {})",
            every
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut states: Vec<AgentState> = runnable
        .into_iter()
        .map(|agent| {
            let usage = usage::read(&agent);
            AgentState {
                blocked_until: usage.blocked_until.filter(|u| *u > start),
                agent,
                usage,
                runs: 0,
                limits: 0,
                failures_in_row: 0,
                retired: false,
                minutes: 0,
            }
        })
        .collect();
    for s in &states {
        log.emit("agent", &s.agent.name, "", &usage_line(&s.agent, &s.usage));
    }
    keep_awake();

    let (items, reports) = sources::collect(cfg, &every);
    let snippets = items.len();
    let candidates = ideas::rank(items, 60);
    let source_names: Vec<String> = reports
        .iter()
        .filter(|r| r.items > 0)
        .map(|r| r.name.clone())
        .collect();
    log.emit(
        "mined",
        "",
        "",
        &format!(
            "read {} sources ({}) · {snippets} snippets → {} ideas",
            source_names.len(),
            source_names.join(", "),
            candidates.len()
        ),
    );

    let mut task_list: Vec<Task> = Vec::new();
    if let Some(prompt) = &opts.prompt {
        let t = tasks::pinned(
            prompt,
            "You asked for this before going to sleep.",
            &night,
            &task_list,
        );
        task_list.push(t);
    }
    if !opts.dry_run {
        for pin in take_queue() {
            let t = tasks::pinned(
                &pin,
                "You pinned this with `sleepytoken pin`.",
                &night,
                &task_list,
            );
            task_list.push(t);
        }
    }

    if opts.dry_run {
        println!();
        println!(
            "{}",
            ui::bold("Top ideas tonight (dry run, no agent was started):")
        );
        for c in candidates.iter().take(10) {
            println!(
                "  {} {} {}",
                ui::moon(&format!("{:>2}.", c.id)),
                util::cut(&c.text, 90),
                ui::dim(&format!("· {} ×{}", c.sources.join(", "), c.mentions))
            );
        }
        if let Err(err) = std::fs::remove_dir_all(&night) {
            eprintln!("sleepytoken: failed to remove {}: {err}", night.display());
        }
        return Ok(());
    }

    let want = opts
        .first_pick
        .min(opts.max_tasks)
        .saturating_sub(task_list.len());
    if want > 0 && !candidates.is_empty() {
        let order = picker_order(&states, opts.picker.as_deref());
        let mut picked = false;
        for i in order {
            if states[i].blocked_until.is_some() {
                continue;
            }
            log.emit(
                "note",
                "",
                "",
                &format!(
                    "{} is reading the ideas and choosing tonight's work",
                    states[i].agent.name
                ),
            );
            match pick(
                &states[i].agent,
                &candidates,
                want,
                &task_list,
                &night,
                opts.wake,
            ) {
                Ok(picks) => {
                    states[i].runs += 1;
                    for p in &picks {
                        let t = tasks::from_pick(p, &candidates, &night, &task_list);
                        task_list.push(t);
                    }
                    picked = !picks.is_empty();
                    break;
                }
                Err(Outcome::Limit(reset)) => {
                    let until = reset.filter(|r| *r > Local::now()).unwrap_or_else(|| {
                        Local::now() + chrono::Duration::minutes(opts.retry_minutes as i64)
                    });
                    states[i].limits += 1;
                    states[i].blocked_until = Some(until);
                    log.emit(
                        "limit",
                        &states[i].agent.name,
                        "",
                        &format!("back at {}", until.format("%H:%M")),
                    );
                }
                Err(other) => {
                    log.emit(
                        "fail",
                        &states[i].agent.name,
                        "",
                        &format!("could not pick: {other:?}"),
                    );
                }
            }
        }
        if !picked {
            log.emit(
                "note",
                "",
                "",
                "no agent could pick, so tonight runs the top ideas as ranked",
            );
            for c in candidates.iter().take(want) {
                let pick = tasks::Pick {
                    title: util::cut(&c.text, 60),
                    kind: Some(if c.repo.is_some() { "fix" } else { "build" }.into()),
                    repo: c.repo.as_ref().map(|r| r.display().to_string()),
                    why: Some(format!(
                        "Came up {} time(s), last on {}.",
                        c.mentions, c.last_seen
                    )),
                    brief: Some(c.text.clone()),
                    candidates: vec![serde_json::Value::from(c.id)],
                };
                let t = tasks::from_pick(&pick, &candidates, &night, &task_list);
                task_list.push(t);
            }
        }
    }

    for t in &mut task_list {
        tasks::prepare(t, &date)?;
        let detail = if t.kind == "fix" {
            format!("· fix on branch {}", t.branch.as_deref().unwrap_or("?"))
        } else {
            format!("· {} · {}", t.kind, util::cut(&t.why, 90))
        };
        log.emit("picked", "", &t.slug, &detail);
    }
    if task_list.is_empty() {
        log.emit(
            "end",
            "",
            "",
            "nothing to work on tonight. Pin something with `sleepytoken pin \"...\"`.",
        );
        return Ok(());
    }

    let shared = Mutex::new(Shared {
        tasks: task_list,
        agents: states,
        candidates,
        refilling: false,
        no_more_ideas: false,
        start,
    });
    let _ = ctrlc::set_handler(runner::request_stop);
    let count = shared.lock().map(|s| s.agents.len()).unwrap_or(0);
    std::thread::scope(|scope| {
        for i in 0..count {
            let shared = &shared;
            let log = &log;
            let opts = &opts;
            let night = night.as_path();
            let date = date.as_str();
            scope.spawn(move || worker(i, shared, log, opts, night, date));
        }
    });

    let shared = shared.into_inner().unwrap_or_else(|e| e.into_inner());
    save(&night, &shared.tasks);
    let summary = report::write(&night, &shared.tasks, &shared.agents, start, Local::now())?;
    log.emit("end", "", "", &summary);
    Ok(())
}

fn picker_order(states: &[AgentState], picker: Option<&str>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by_key(|&i| {
        let name = states[i].agent.name.as_str();
        let chosen = picker == Some(name);
        let left = states[i].usage.left_percent.unwrap_or(50.0);
        let pref = PREFERENCE
            .iter()
            .position(|p| *p == name)
            .unwrap_or(PREFERENCE.len());
        (!chosen, -(left as i64), pref)
    });
    order
}

fn pick(
    agent: &Agent,
    candidates: &[Candidate],
    count: usize,
    taken: &[Task],
    night: &Path,
    wake: DateTime<Local>,
) -> std::result::Result<Vec<tasks::Pick>, Outcome> {
    let dir = night.join(".picker");
    std::fs::create_dir_all(&dir).map_err(|e| Outcome::Failed(e.to_string()))?;
    let titles: Vec<String> = taken.iter().map(|t| t.title.clone()).collect();
    let prompt = prompts::pick(candidates, count, &titles);
    let n = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    let log = dir.join(format!("{:02}-{}.log", n + 1, agent.name));
    let deadline = (Local::now() + chrono::Duration::minutes(20)).min(wake);
    let matcher = Matcher::new(&agent.limit_patterns);
    match runner::invoke(agent, &matcher, &prompt, &dir, &log, deadline, &mut || {}) {
        Outcome::Ok => {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let picks = tasks::parse_picks(&text);
            if picks.is_empty() {
                Err(Outcome::Failed("the reply had no JSON list".into()))
            } else {
                let mut fresh: Vec<tasks::Pick> = Vec::new();
                for p in picks {
                    let dup = taken
                        .iter()
                        .any(|t| t.title.eq_ignore_ascii_case(&util::cut(&p.title, 80)))
                        || fresh.iter().any(|f| f.title.eq_ignore_ascii_case(&p.title));
                    if !dup {
                        fresh.push(p);
                    }
                }
                Ok(fresh.into_iter().take(count).collect())
            }
        }
        other => Err(other),
    }
}

fn save(night: &Path, tasks: &[Task]) {
    if let Ok(text) = serde_json::to_string_pretty(tasks)
        && let Err(err) = std::fs::write(night.join("tasks.json"), text)
    {
        eprintln!("sleepytoken: failed to write tasks.json: {err}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerAvailability {
    Available,
    None,
}

fn choose(tasks: &[Task], me: &str, peers: PeerAvailability) -> Option<usize> {
    let open = |t: &&Task| {
        t.status == Status::Pending
            && !(peers == PeerAvailability::Available && t.limited_by.iter().any(|a| a == me))
    };
    let mine = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| open(t) && t.last_agent.as_deref() == Some(me))
        .map(|(i, _)| i)
        .next();
    mine.or_else(|| {
        tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| open(t))
            .min_by_key(|(_, t)| t.runs)
            .map(|(i, _)| i)
    })
}

fn worker(i: usize, shared: &Mutex<Shared>, log: &Log, opts: &Options, night: &Path, date: &str) {
    let lock = || shared.lock().unwrap_or_else(|e| e.into_inner());
    let (agent, matcher) = {
        let s = lock();
        let a = s.agents[i].agent.clone();
        let m = Matcher::new(&a.limit_patterns);
        (a, m)
    };
    let me = agent.name.as_str();
    loop {
        let now = Local::now();
        if now >= opts.wake || runner::stopped() {
            break;
        }
        let (blocked, retired) = {
            let s = lock();
            (s.agents[i].blocked_until, s.agents[i].retired)
        };
        if retired {
            break;
        }
        if let Some(until) = blocked {
            if until > now {
                if until >= opts.wake {
                    log.emit(
                        "idle",
                        me,
                        "",
                        &format!(
                            "resets at {}, after your wake time, so it is done for tonight",
                            until.format("%H:%M")
                        ),
                    );
                    break;
                }
                sleep_until(until.min(opts.wake));
                continue;
            }
            lock().agents[i].blocked_until = None;
            log.emit("back", me, "", "window reset, back to work");
        }

        let picked = {
            let mut s = lock();
            let now = Local::now();
            let others_ready = s
                .agents
                .iter()
                .enumerate()
                .any(|(j, a)| j != i && !a.retired && a.blocked_until.is_none_or(|u| u <= now));
            let peers = if others_ready {
                PeerAvailability::Available
            } else {
                PeerAvailability::None
            };
            match choose(&s.tasks, me, peers) {
                Some(idx) => {
                    s.tasks[idx].status = Status::Running;
                    Some((idx, s.tasks[idx].clone()))
                }
                None => None,
            }
        };
        let Some((idx, task)) = picked else {
            let refill = {
                let mut s = lock();
                let ok = !s.refilling
                    && !s.no_more_ideas
                    && s.tasks.len() < opts.max_tasks
                    && !s.candidates.is_empty();
                if ok {
                    s.refilling = true;
                }
                ok.then(|| (s.candidates.clone(), s.tasks.clone()))
            };
            if let Some((candidates, taken)) = refill {
                let want = (opts.max_tasks - taken.len()).min(2);
                log.emit(
                    "note",
                    me,
                    "",
                    &format!("{me} is choosing more work from your ideas"),
                );
                let result = pick(&agent, &candidates, want, &taken, night, opts.wake);
                let mut s = lock();
                s.refilling = false;
                s.agents[i].runs += 1;
                match result {
                    Ok(picks) => {
                        let mut added = 0;
                        for p in &picks {
                            let mut t = tasks::from_pick(p, &candidates, night, &s.tasks);
                            if s.tasks
                                .iter()
                                .any(|x| x.title.eq_ignore_ascii_case(&t.title))
                            {
                                continue;
                            }
                            if tasks::prepare(&mut t, date).is_ok() {
                                log.emit(
                                    "picked",
                                    "",
                                    &t.slug,
                                    &format!("· {} · {}", t.kind, util::cut(&t.why, 90)),
                                );
                                s.tasks.push(t);
                                added += 1;
                            }
                        }
                        if added == 0 {
                            s.no_more_ideas = true;
                        }
                    }
                    Err(Outcome::Limit(reset)) => {
                        let until = reset.filter(|r| *r > Local::now()).unwrap_or_else(|| {
                            Local::now() + chrono::Duration::minutes(opts.retry_minutes as i64)
                        });
                        s.agents[i].limits += 1;
                        s.agents[i].blocked_until = Some(until);
                        log.emit(
                            "limit",
                            me,
                            "",
                            &format!("back at {}", until.format("%H:%M")),
                        );
                    }
                    Err(_) => s.no_more_ideas = true,
                }
                continue;
            }
            let busy = {
                let s = lock();
                s.refilling || s.tasks.iter().any(|t| t.status == Status::Running)
            };
            if busy {
                sleep_until((Local::now() + chrono::Duration::seconds(5)).min(opts.wake));
                continue;
            }
            log.emit("idle", me, "", "nothing left to work on");
            break;
        };

        if let Some(prev) = task.last_agent.as_deref()
            && prev != me
        {
            log.emit("handoff", me, &task.slug, "");
        }
        let grilling = matches!(task.phase(), Phase::Grill);
        let (prompt, label) = match task.phase() {
            Phase::Grill => (prompts::grill(&task.kind), "grilling"),
            Phase::Build { continuing } => {
                let mode = if continuing {
                    prompts::BuildMode::Continuing
                } else {
                    prompts::BuildMode::Fresh
                };
                (prompts::build(&task.kind, mode), "building")
            }
        };
        log.emit("phase", me, &task.slug, label);
        let run_no = task.runs + 1;
        let log_path = task
            .dir
            .join(".sleepytoken")
            .join(format!("{run_no:02}-{me}-{label}.log"));
        let started = Local::now();
        let deadline =
            (started + chrono::Duration::minutes(opts.run_minutes as i64)).min(opts.wake);
        let live_usage = agent.usage == crate::agents::UsageKind::Codex;
        let mut last_save = std::time::Instant::now();
        let mut last_check = std::time::Instant::now();
        let mut low_saved = false;
        let mut tick = || {
            let mut why = None;
            if live_usage && !low_saved && last_check.elapsed() >= Duration::from_secs(60) {
                last_check = std::time::Instant::now();
                if let Some(left) = usage::read(&agent).left_percent
                    && left <= opts.save_at
                {
                    low_saved = true;
                    why = Some(format!("{left:.0}% left"));
                }
            }
            if why.is_none() && last_save.elapsed() >= Duration::from_secs(15 * 60) {
                why = Some("checkpoint".to_string());
            }
            if let Some(why) = why {
                last_save = std::time::Instant::now();
                let msg = format!("sleepytoken: {me} saved mid-run ({why})");
                let stat = tasks::checkpoint(&task.dir, &msg);
                log.emit(
                    "saved",
                    me,
                    &task.slug,
                    &format!("{why} · {}", stat.as_deref().unwrap_or("nothing new")),
                );
                refresh_report(shared, night);
            }
        };
        let outcome = runner::invoke(
            &agent, &matcher, &prompt, &task.dir, &log_path, deadline, &mut tick,
        );

        let mut s = lock();
        let st = &mut s.agents[i];
        st.runs += 1;
        st.minutes += (Local::now() - started).num_minutes();
        let mut retire = false;
        match &outcome {
            Outcome::Limit(reset) => {
                st.limits += 1;
                st.failures_in_row = 0;
                let until = reset.filter(|r| *r > Local::now()).unwrap_or_else(|| {
                    Local::now() + chrono::Duration::minutes(opts.retry_minutes as i64)
                });
                st.blocked_until = Some(until);
                log.emit(
                    "limit",
                    me,
                    &task.slug,
                    &format!(
                        "back at {} · {} goes back in the queue",
                        until.format("%H:%M"),
                        task.slug
                    ),
                );
            }
            Outcome::Ok => st.failures_in_row = 0,
            Outcome::Failed(_) | Outcome::Timeout => {
                st.failures_in_row += 1;
                retire = st.failures_in_row >= 3;
                st.retired = retire;
            }
        }
        let t = &mut s.tasks[idx];
        t.runs += 1;
        t.last_agent = Some(me.to_owned());
        if !t.agents.iter().any(|a| a == me) {
            t.agents.push(me.to_owned());
        }
        t.status = Status::Pending;
        if matches!(outcome, Outcome::Limit(_)) {
            if !t.limited_by.iter().any(|a| a == me) {
                t.limited_by.push(me.to_owned());
            }
        } else {
            t.limited_by.clear();
        }
        match &outcome {
            Outcome::Ok if grilling => {
                if t.dir.join("SPEC.md").is_file() {
                    log.emit("made", me, &t.slug, "SPEC.md");
                } else {
                    t.failures += 1;
                    log.emit("fail", me, &t.slug, "finished without writing SPEC.md");
                }
            }
            Outcome::Ok if t.finished() => {
                t.status = Status::Done;
                log.emit("done", me, &t.slug, "");
            }
            Outcome::Ok => log.emit("made", me, &t.slug, "progress saved"),
            Outcome::Failed(msg) => {
                t.failures += 1;
                log.emit("fail", me, &t.slug, msg);
            }
            Outcome::Timeout if Local::now() >= opts.wake || runner::stopped() => {}
            Outcome::Timeout => {
                t.failures += 1;
                log.emit(
                    "fail",
                    me,
                    &t.slug,
                    &format!("still running after {} min, stopped it", opts.run_minutes),
                );
            }
            Outcome::Limit(_) => {}
        }
        if t.status != Status::Done && (t.failures >= 3 || t.runs >= 12) {
            t.status = Status::Failed;
            t.note.push_str("\n(gave up after repeated failures)");
        }
        if retire {
            log.emit("retire", me, "", "stopped after 3 failures in a row");
        }
        drop(s);
        let stop_reason = match &outcome {
            Outcome::Ok => None,
            Outcome::Limit(_) => Some("it hit its usage limit"),
            Outcome::Timeout if Local::now() >= opts.wake => {
                Some("the night ended at your wake time")
            }
            Outcome::Timeout if runner::stopped() => Some("you stopped the night"),
            Outcome::Timeout => Some("its run took too long"),
            Outcome::Failed(_) => Some("it exited with an error"),
        };
        if let Some(why) = stop_reason {
            let tail = util::read_tail(&log_path, 4096);
            let last = tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            tasks::note_stop(&task.dir, me, why, &util::cut(last, 160));
        }
        let msg = format!(
            "sleepytoken: {me} run {run_no} ({label}){}",
            stop_reason
                .map(|w| format!(", stopped: {w}"))
                .unwrap_or_default()
        );
        if let Some(stat) = tasks::checkpoint(&task.dir, &msg) {
            log.emit("saved", me, &task.slug, &stat);
        }
        refresh_report(shared, night);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(slug: &str, status: Status, last: Option<&str>, runs: u32) -> Task {
        let mut t = tasks::pinned(slug, "", Path::new("/tmp"), &[]);
        t.status = status;
        t.last_agent = last.map(str::to_string);
        t.runs = runs;
        t
    }

    #[test]
    fn workers_keep_their_own_task_first() {
        let list = vec![
            task("a", Status::Pending, None, 0),
            task("b", Status::Pending, Some("codex"), 2),
            task("c", Status::Running, Some("claude"), 1),
        ];
        assert_eq!(choose(&list, "codex", PeerAvailability::Available), Some(1));
        assert_eq!(
            choose(&list, "claude", PeerAvailability::Available),
            Some(0)
        );
        let mut limited = list.clone();
        limited[1].limited_by = vec!["codex".into()];
        assert_eq!(
            choose(&limited, "codex", PeerAvailability::Available),
            Some(0)
        );
        assert_eq!(
            choose(&limited[1..], "codex", PeerAvailability::Available),
            None
        );
        assert_eq!(
            choose(&limited[1..], "codex", PeerAvailability::None),
            Some(0)
        );
        let none = vec![task("x", Status::Done, None, 1)];
        assert_eq!(choose(&none, "claude", PeerAvailability::Available), None);
    }
}
