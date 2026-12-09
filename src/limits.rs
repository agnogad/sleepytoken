use std::sync::OnceLock;

use chrono::{DateTime, Datelike, Duration, Local, NaiveTime, TimeZone};
use regex::Regex;

pub const COMMON_PATTERNS: &[&str] = &[
    r"(?i)usage limit",
    r"(?i)hit your (?:[\w-]+ ){0,3}limit",
    r"(?i)\blimit reached",
    r"(?i)rate[- ]limit(?:ed| exceeded| reached)",
    r"(?i)quota (?:exceeded|exhausted)",
    r"(?i)resource_exhausted",
    r"(?i)too many requests",
    r"(?i)out of (?:credits|tokens|usage)",
    r"(?i)(?:weekly|daily|monthly) limit",
    r"\b429\b",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    Ok,
    Failed,
}

pub struct Matcher {
    patterns: Vec<Regex>,
}

impl Matcher {
    pub fn new(extra: &[String]) -> Matcher {
        let mut patterns: Vec<Regex> = COMMON_PATTERNS
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();
        for p in extra {
            if let Ok(re) = Regex::new(p) {
                patterns.push(re);
            }
        }
        Matcher { patterns }
    }

    pub fn hit(&self, tail: &str, exit: ExitStatus, total_len: u64) -> bool {
        if exit == ExitStatus::Ok && total_len > 4096 {
            return false;
        }
        let window = last_chars(tail, 3000);
        self.patterns.iter().any(|re| re.is_match(window))
    }
}

fn last_chars(text: &str, n: usize) -> &str {
    if text.len() <= n {
        return text;
    }
    let mut start = text.len() - n;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn re(cell: &'static OnceLock<Option<Regex>>, pattern: &str) -> Option<&'static Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

pub fn parse_reset(text: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let text = last_chars(text, 3000);
    static EPOCH: OnceLock<Option<Regex>> = OnceLock::new();
    static IN: OnceLock<Option<Regex>> = OnceLock::new();
    static PART: OnceLock<Option<Regex>> = OnceLock::new();
    static CLOCK: OnceLock<Option<Regex>> = OnceLock::new();

    let epoch = re(&EPOCH, r#"(?:\||resets?_at"?\s*[:=]\s*)(\d{10})\b"#)?;
    if let Some(c) = epoch.captures_iter(text).last() {
        let secs: i64 = c[1].parse().ok()?;
        return Local.timestamp_opt(secs, 0).single();
    }

    let within = re(
        &IN,
        r"(?i)(?:try again in|resets? in|available in|retry in|wait)\s+((?:\d+\s*(?:days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b[\s,and]*)+)",
    )?;
    if let Some(c) = within.captures_iter(text).last() {
        let part = re(
            &PART,
            r"(?i)(\d+)\s*(days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b",
        )?;
        let mut total = Duration::zero();
        for p in part.captures_iter(&c[1]) {
            let n: i64 = p[1].parse().unwrap_or(0);
            let unit = p[2].to_ascii_lowercase();
            total += match unit.chars().next() {
                Some('d') => Duration::days(n),
                Some('h') => Duration::hours(n),
                Some('m') => Duration::minutes(n),
                _ => Duration::seconds(n),
            };
        }
        if total > Duration::zero() {
            return Some(now + total);
        }
    }

    let clock = re(
        &CLOCK,
        r"(?i)(?:resets?|reset at|try again at|available at|until)\s+(?:on\s+)?(?:at\s+)?(?:(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+(\d{1,2})(?:,?\s+\d{4})?\s+(?:at\s+)?)?(\d{1,2})(?::(\d{2}))?\s*([ap]\.?m\.?)?",
    )?;
    let c = clock.captures_iter(text).last()?;
    let mut hour: u32 = c[3].parse().ok()?;
    let minute: u32 = c.get(4).map_or(Some(0), |m| m.as_str().parse().ok())?;
    match c.get(5).map(|m| m.as_str().to_ascii_lowercase()) {
        Some(ampm) if ampm.starts_with('p') && hour < 12 => hour += 12,
        Some(ampm) if ampm.starts_with('a') && hour == 12 => hour = 0,
        Some(_) => {}
        None if c.get(4).is_none() => return None,
        None => {}
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    if let (Some(mon), Some(day)) = (c.get(1), c.get(2)) {
        let month = month_number(mon.as_str())?;
        let day: u32 = day.as_str().parse().ok()?;
        let mut year = now.year();
        let mut date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
        if date < now.date_naive() - Duration::days(1) {
            year += 1;
            date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
        }
        return Local.from_local_datetime(&date.and_time(time)).earliest();
    }
    let today = Local
        .from_local_datetime(&now.date_naive().and_time(time))
        .earliest()?;
    Some(if today <= now {
        today + Duration::days(1)
    } else {
        today
    })
}

fn month_number(name: &str) -> Option<u32> {
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let key = name.to_ascii_lowercase();
    months
        .iter()
        .position(|m| key.starts_with(m))
        .map(|i| i as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, 8, h, m, 0).unwrap()
    }

    #[test]
    fn detects_limits_only_near_the_end_or_on_failure() {
        let m = Matcher::new(&[]);
        assert!(m.hit(
            "Claude AI usage limit reached|1796000000",
            ExitStatus::Failed,
            40
        ));
        assert!(m.hit(
            "You've hit your limit · resets 3am (Europe/Istanbul)",
            ExitStatus::Failed,
            60
        ));
        assert!(m.hit("Error: 429 Too Many Requests", ExitStatus::Failed, 30));
        assert!(m.hit("You've hit your monthly spend limit · your Fable limit resets Nov 25 at 9am (Europe/Istanbul). Switch to another model to continue.", ExitStatus::Failed, 120));
        assert!(!m.hit("all done", ExitStatus::Failed, 8));
        let long = format!(
            "{}\nadded a rate limiter, fixed usage limit docs",
            "x".repeat(5000)
        );
        assert!(!m.hit(&long, ExitStatus::Ok, long.len() as u64));
    }

    #[test]
    fn custom_patterns() {
        let m = Matcher::new(&["out of juice".to_string()]);
        assert!(m.hit("agent: out of juice", ExitStatus::Failed, 20));
    }

    #[test]
    fn epoch_reset() {
        let t = parse_reset("Claude AI usage limit reached|1796000000", at(1, 0)).unwrap();
        assert_eq!(t.timestamp(), 1_796_000_000);
        let t = parse_reset(r#"{"resets_at":1794583192}"#, at(1, 0)).unwrap();
        assert_eq!(t.timestamp(), 1_794_583_192);
    }

    #[test]
    fn relative_reset() {
        let now = at(1, 0);
        let t = parse_reset("Try again in 2 hours 30 minutes.", now).unwrap();
        assert_eq!(t, now + Duration::minutes(150));
        let t = parse_reset("quota exceeded, retry in 45s", now).unwrap();
        assert_eq!(t, now + Duration::seconds(45));
    }

    #[test]
    fn clock_reset_rolls_to_tomorrow() {
        let t = parse_reset(
            "You've hit your limit · resets 3am (Europe/Istanbul)",
            at(1, 0),
        )
        .unwrap();
        assert_eq!(t, at(3, 0));
        let t = parse_reset("5-hour limit reached ∙ resets 12:30am", at(23, 0)).unwrap();
        assert_eq!(t, at(0, 30) + Duration::days(1));
        let t = parse_reset("try again at 3:05 PM", at(1, 0)).unwrap();
        assert_eq!(t, at(15, 5));
    }

    #[test]
    fn dated_reset() {
        let t = parse_reset("weekly limit reached, resets Dec 11 at 9am", at(1, 0)).unwrap();
        assert_eq!(t, Local.with_ymd_and_hms(2026, 12, 11, 9, 0, 0).unwrap());
    }

    #[test]
    fn claude_spend_limit_text() {
        let text = "You've hit your monthly spend limit · your Fable limit resets Nov 25 at 9am (Europe/Istanbul). Switch to another model to continue.";
        let t = parse_reset(
            text,
            Local.with_ymd_and_hms(2026, 11, 21, 18, 2, 0).unwrap(),
        )
        .unwrap();
        assert_eq!(t, Local.with_ymd_and_hms(2026, 11, 25, 9, 0, 0).unwrap());
    }

    #[test]
    fn bare_numbers_are_not_times() {
        assert_eq!(
            parse_reset("limit reached until 3 files are done", at(1, 0)),
            None
        );
    }
}
