use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Local};

use crate::agents::Agent;
use crate::limits::{self, Matcher};
use crate::util;

static STOP: AtomicBool = AtomicBool::new(false);

pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

pub fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ok,
    Limit(Option<DateTime<Local>>),
    Failed(String),
    Timeout,
}

pub fn invoke(
    agent: &Agent,
    matcher: &Matcher,
    prompt: &str,
    cwd: &Path,
    log: &Path,
    deadline: DateTime<Local>,
    tick: &mut dyn FnMut(),
) -> Outcome {
    let argv = agent.argv(prompt);
    let Some((bin, args)) = argv.split_first() else {
        return Outcome::Failed("empty command".into());
    };
    let start_len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    else {
        return Outcome::Failed(format!("cannot write {}", log.display()));
    };
    let Ok(err_file) = file.try_clone() else {
        return Outcome::Failed("cannot clone log handle".into());
    };
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("SLEEPYTOKEN", "1")
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(err_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("could not start {bin}: {e}")),
    };
    let mut last_tick = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Local::now() < deadline && !stopped() => {
                std::thread::sleep(Duration::from_millis(500));
                if last_tick.elapsed() >= Duration::from_secs(30) {
                    last_tick = std::time::Instant::now();
                    tick();
                }
            }
            _ => {
                stop(&mut child);
                break None;
            }
        }
    };
    let end_len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(start_len);
    let written = end_len.saturating_sub(start_len);
    let tail = util::read_tail(log, written.min(8192));
    let Some(status) = status else {
        return Outcome::Timeout;
    };
    let exit = if status.success() {
        limits::ExitStatus::Ok
    } else {
        limits::ExitStatus::Failed
    };
    if matcher.hit(&tail, exit, written) {
        return Outcome::Limit(limits::parse_reset(&tail, Local::now()));
    }
    if status.success() {
        Outcome::Ok
    } else {
        let last = tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        Outcome::Failed(format!(
            "exit {}: {}",
            status.code().unwrap_or(-1),
            util::cut(last, 120)
        ))
    }
}

fn stop(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let group = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-TERM", &group]).status();
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = Command::new("kill").args(["-KILL", &group]).status();
    }
    let _ = child.kill();
    let _ = child.wait();
}
