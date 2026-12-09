mod agents;
mod config;
mod events;
mod ideas;
mod limits;
mod night;
mod prompts;
mod report;
mod runner;
mod sources;
mod tasks;
mod ui;
mod usage;
mod util;

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveTime, TimeZone};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "sleepytoken",
    version,
    about = "Spend the tokens you would waste. While you sleep, every coding agent you have works through the ideas in your own notes and sessions, until each usage limit runs out."
)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Config file (default ~/.sleepytoken/config.toml)"
    )]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(
        about = "Start the night: mine your ideas, pick work, and run every agent until its budget is spent or you wake up"
    )]
    Run {
        #[arg(
            help = "Something specific to do first (optional). It never asks a question after this."
        )]
        prompt: Option<String>,
        #[arg(
            long,
            help = "Wake time, HH:MM (default 08:00 or `wake` in the config)"
        )]
        until: Option<String>,
        #[arg(
            long = "for",
            value_name = "DURATION",
            help = "Run for a while instead, like 6h or 90m"
        )]
        for_: Option<String>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Only these agents, like claude,codex"
        )]
        agents: Option<Vec<String>>,
        #[arg(long, help = "Most tasks to take on tonight (default 6)")]
        max_tasks: Option<usize>,
        #[arg(long, help = "Mine and rank ideas, show the plan, start no agent")]
        dry_run: bool,
        #[arg(long, help = "Where the night's folders go (default ~/sleepytoken)")]
        out: Option<PathBuf>,
    },
    #[command(about = "Show the ideas mined from your sessions, notes and trackers, ranked")]
    Ideas {
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(long, help = "Print JSON")]
        json: bool,
    },
    #[command(
        about = "Show every agent sleepytoken knows, whether it is installed, and how much budget it has left"
    )]
    Status,
    #[command(
        about = "Queue something for tonight. It runs before the ideas sleepytoken finds itself"
    )]
    Pin {
        #[arg(required = true)]
        text: Vec<String>,
    },
    #[command(about = "Print the morning report of the latest night (or of a given folder)")]
    Report { night: Option<PathBuf> },
    #[command(about = "Play back a night's log in a few seconds (made for screen recordings)")]
    Replay {
        night: Option<PathBuf>,
        #[arg(
            long,
            default_value_t = 20.0,
            help = "How long the whole night takes to play"
        )]
        seconds: f64,
    },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = real_main(cli) {
        ui::fail(&format!("{e:#}"));
        std::process::exit(1);
    }
}

fn wake_at(text: &str, now: DateTime<Local>) -> Result<DateTime<Local>> {
    let time = NaiveTime::parse_from_str(text.trim(), "%H:%M")
        .with_context(|| format!("wake time {text:?} is not HH:MM"))?;
    let today = now.date_naive();
    let scheduled = Local.from_local_datetime(&today.and_time(time));
    if let Some(wake) = scheduled
        .earliest()
        .filter(|wake| *wake > now)
        .or_else(|| scheduled.latest().filter(|wake| *wake > now))
    {
        return Ok(wake);
    }
    if scheduled.earliest().is_none() && time > now.time() {
        bail!("that wake time does not exist today");
    }
    let tomorrow = today.succ_opt().context("wake date is out of range")?;
    Local
        .from_local_datetime(&tomorrow.and_time(time))
        .earliest()
        .context("that wake time does not exist tomorrow")
}

fn latest_night(cfg: &config::Config, given: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = given {
        return Ok(p);
    }
    let out = cfg.out_dir();
    let mut nights: Vec<PathBuf> = std::fs::read_dir(&out)
        .with_context(|| format!("no nights in {}", out.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("events.jsonl").is_file())
        .collect();
    nights.sort_by_key(|p| util::mtime(&p.join("events.jsonl")));
    nights.pop().context("no night has run yet")
}

fn real_main(cli: Cli) -> Result<()> {
    let cfg = config::Config::load(cli.config.as_deref())?;
    match cli.command {
        Cmd::Run {
            prompt,
            until,
            for_,
            agents,
            max_tasks,
            dry_run,
            out,
        } => {
            let now = Local::now();
            let wake = match (for_, until.or(cfg.wake.clone())) {
                (Some(d), _) => {
                    let d = util::parse_duration(&d)
                        .context("--for takes a duration like 6h or 90m")?;
                    let d = chrono::Duration::from_std(d).context("--for duration is too large")?;
                    now.checked_add_signed(d)
                        .context("--for duration is too large")?
                }
                (None, Some(t)) => wake_at(&t, now)?,
                (None, None) => wake_at("08:00", now)?,
            };
            let opts = night::Options {
                prompt,
                wake,
                only_agents: agents,
                dry_run,
                out: out.unwrap_or_else(|| cfg.out_dir()),
                max_tasks: max_tasks.or(cfg.max_tasks).unwrap_or(6),
                first_pick: cfg.first_pick.unwrap_or(3),
                run_minutes: cfg.run_minutes.unwrap_or(90),
                retry_minutes: cfg.retry_minutes.unwrap_or(45),
                picker: cfg.picker.clone(),
                save_at: cfg.save_at_percent.unwrap_or(1.0),
            };
            night::run(&cfg, opts)
        }
        Cmd::Ideas { limit, json } => {
            let every = agents::all(&cfg);
            let (items, reports) = sources::collect(&cfg, &every);
            let ranked = ideas::rank(items, limit);
            if json {
                println!("{}", serde_json::to_string_pretty(&ranked)?);
                return Ok(());
            }
            ui::banner(env!("CARGO_PKG_VERSION"));
            for r in &reports {
                println!(
                    "  {} {:>5} {}",
                    ui::bold(&format!("{:<18}", r.name)),
                    r.items,
                    ui::dim(&r.note)
                );
            }
            println!();
            for c in &ranked {
                println!(
                    "{} {}\n    {}",
                    ui::moon(&format!("{:>2}.", c.id)),
                    util::cut(&c.text, 110),
                    ui::dim(&format!(
                        "{} · ×{} · last {}{}",
                        c.sources.join(", "),
                        c.mentions,
                        c.last_seen,
                        c.repo
                            .as_ref()
                            .map(|r| format!(" · {}", util::tilde(r)))
                            .unwrap_or_default()
                    ))
                );
            }
            Ok(())
        }
        Cmd::Status => {
            ui::banner(env!("CARGO_PKG_VERSION"));
            for agent in agents::all(&cfg) {
                if agent.path.is_none() {
                    println!(
                        "  {} {}",
                        ui::dim(&format!("{:<8}", agent.name)),
                        ui::dim("not installed")
                    );
                    continue;
                }
                let usage = usage::read(&agent);
                println!(
                    "  {} {}",
                    ui::bold(&format!("{:<8}", agent.name)),
                    night::usage_line(&agent, &usage)
                );
            }
            let queued = std::fs::read_to_string(night::queue_path()).unwrap_or_default();
            let n = queued.lines().filter(|l| l.starts_with("- ")).count();
            if n > 0 {
                println!("\n{} {n} pinned for tonight", ui::moon("☾"));
            }
            Ok(())
        }
        Cmd::Pin { text } => {
            let text = text.join(" ");
            let path = night::queue_path();
            std::fs::create_dir_all(path.parent().unwrap_or(&util::state_dir()))?;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            writeln!(f, "- {}", text.replace('\n', " "))?;
            ui::ok(&format!("pinned for tonight: {text}"));
            Ok(())
        }
        Cmd::Report { night } => {
            let dir = latest_night(&cfg, night)?;
            let report = dir.join("REPORT.md");
            if !report.is_file() {
                bail!(
                    "{} has no REPORT.md yet (the night may still be running)",
                    dir.display()
                );
            }
            print!("{}", std::fs::read_to_string(report)?);
            Ok(())
        }
        Cmd::Replay { night, seconds } => {
            let dir = latest_night(&cfg, night)?;
            let list = events::read(&dir.join("events.jsonl"));
            if list.is_empty() {
                bail!("{} has no events", dir.display());
            }
            let span = (list.last().map(|e| e.t).unwrap_or_else(Local::now) - list[0].t)
                .num_milliseconds()
                .max(1) as f64;
            for (i, e) in list.iter().enumerate() {
                if i > 0 {
                    let gap = (e.t - list[i - 1].t).num_milliseconds().max(0) as f64;
                    let ms = (gap / span * seconds * 1000.0).clamp(90.0, 1600.0);
                    std::thread::sleep(Duration::from_millis(ms as u64));
                }
                events::show(e);
                if let Err(err) = std::io::stdout().flush() {
                    eprintln!("sleepytoken: stdout flush failed: {err}");
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    #[test]
    fn next_day_keeps_the_requested_local_clock_time() {
        for (month, day) in [(3, 7), (10, 31)] {
            let now = Local
                .with_ymd_and_hms(2026, month, day, 23, 30, 0)
                .single()
                .unwrap();
            let wake = wake_at("07:30", now).unwrap();
            assert_eq!(wake.date_naive(), now.date_naive().succ_opt().unwrap());
            assert_eq!(wake.time(), NaiveTime::from_hms_opt(7, 30, 0).unwrap());
        }
    }
}
