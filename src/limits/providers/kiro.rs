//! Kiro (AWS) quota provider.
//!
//! Ports `fetchKiroLimits` (`providers/kiro/limits.js`). Kiro publishes no usage
//! API: its only quota source is the `kiro-cli` **`/usage` report**, an
//! ANSI-decorated text block the CLI prints. The reference spawns
//! `kiro-cli chat --no-interactive /usage` with `TERM` set, captures stdout or
//! stderr, and parses the text.
//!
//! Running the CLI
//! ---------------
//! This is the one lane in this batch whose reference genuinely shells out, and
//! the reference bounds it. This port keeps every bound:
//!
//! * the argv is **fixed here** and never built from input or settings;
//! * stdin is `/dev/null` so no prompt can block, and both streams are piped;
//! * the wait is bounded by the probe deadline, and the child is killed when it
//!   expires;
//! * only the pinned engine is asked (`--agent-engine=v2`), because a `v3`
//!   engine forwards `/usage` to the model and bills a turn on every refresh.
//!
//! Two of the reference's fallbacks are kept, both triggered only by the CLI's
//! own output: dropping `--agent-engine` when the flag is rejected, and the
//! legacy UI when a 2.x build collapses `/usage` to a plan-only summary (which
//! would otherwise report a plan and no quota). Each is the same binary with the
//! same fixed argv shape and the same deadline, so the bound does not grow.
//!
//! Parsing
//! -------
//! ANSI is stripped, then the report's own shapes are read: `Plan:` /
//! `Estimated Usage | … | KIRO FREE` / `| KIRO FREE |` for the plan, `█ n%` or
//! `(n of m covered` for the meter, `resets on` for the boundary, and the bonus
//! and overage blocks by their labels. A report with no recognisable meter is
//! `unavailable`, never 0%. A **managed** plan legitimately reports a plan name
//! and no quota, which is an answer rather than a failure.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use super::{CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::ProbeEndpoint;
use crate::limits::window::{BoundaryKind, Window};

const KIRO_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "kiro",
    url: "https://kiro.dev/",
    credential: "providers/kiro/cli",
};

/// The fixed argv the pinned engine is asked with.
const V2_ARGS: [&str; 4] = ["chat", "--no-interactive", "--agent-engine=v2", "/usage"];
/// The argv used when the CLI does not know `--agent-engine`.
const PLAIN_ARGS: [&str; 3] = ["chat", "--no-interactive", "/usage"];
/// The legacy-UI argv, used only for the collapsed summary shape.
const V1_ARGS: [&str; 5] = [
    "chat",
    "--no-interactive",
    "--agent-engine=v1",
    "--legacy-ui",
    "/usage",
];

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        // The mapper reads text, so the success recording is the report itself.
        body: "Plan: Q Developer Pro\n\nUsage: ████████░░░░░░░░ 45%\nresets on 2026-12-01\n",
    },
    ProviderFixture {
        name: "unauthorized",
        status: 200,
        body: "error: not logged in. Run kiro-cli login",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "nothing useful here",
    },
    ProviderFixture {
        name: "unavailable",
        status: 500,
        body: "",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct KiroProvider;

pub static KIRO: KiroProvider = KiroProvider;

/// Strip CSI and OSC escape sequences from a terminal report.
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            out.push(character);
            continue;
        }
        match characters.peek() {
            Some('[') => {
                characters.next();
                for next in characters.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                characters.next();
                while let Some(next) = characters.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && characters.peek() == Some(&'\\') {
                        characters.next();
                        break;
                    }
                }
            }
            _ => {
                characters.next();
            }
        }
    }
    out
}

/// The markers that mean the CLI ran but the user is signed out.
const LOGIN_MARKERS: [&str; 5] = [
    "not logged in",
    "login required",
    "failed to initialize auth portal",
    "kiro-cli login",
    "oauth error",
];

/// Read an unsigned decimal number starting at the beginning of `text`.
fn leading_number(text: &str) -> Option<(f64, &str)> {
    let end = text
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let value = text[..end].parse::<f64>().ok()?;
    Some((value, &text[end..]))
}

/// The last number immediately before `end` in `text`.
fn trailing_number(text: &str) -> Option<f64> {
    let trimmed = text.trim_end();
    let start = trimmed
        .rfind(|character: char| !(character.is_ascii_digit() || character == '.'))
        .map(|position| position + 1)
        .unwrap_or(0);
    trimmed[start..].parse::<f64>().ok()
}

/// The plan name and whether it came from the newer `Plan:` line.
fn parse_plan_name(text: &str) -> (String, bool) {
    if let Some(rest) = text.split_once("Plan:").map(|(_, rest)| rest) {
        let name = rest.lines().next().unwrap_or("").trim();
        if !name.is_empty() {
            return (name.to_owned(), true);
        }
    }
    // `Estimated Usage | resets on 2026-06-01 | KIRO FREE`
    if let Some(line) = text
        .lines()
        .find(|line| line.contains("Estimated Usage") && line.contains('|'))
        && let Some(last) = line.rsplit('|').next()
    {
        let name = last.trim();
        if !name.is_empty()
            && name
                .chars()
                .any(|character| character.is_ascii_alphabetic())
            && name.chars().all(|character| {
                character.is_ascii_uppercase() || character.is_ascii_digit() || character == ' '
            })
        {
            return (name.to_owned(), false);
        }
    }
    // `| KIRO FREE |`
    for line in text.lines() {
        if let Some(inner) = line.split('|').nth(1) {
            let name = inner.trim();
            if name.starts_with("KIRO ") {
                return (name.to_owned(), false);
            }
        }
    }
    ("Kiro".to_owned(), false)
}

/// A plan name in display form: `KIRO FREE` becomes `Kiro Free`.
fn display_plan_name(plan: &str) -> String {
    let cleaned = plan.split_whitespace().collect::<Vec<_>>().join(" ");
    if !cleaned.to_ascii_lowercase().contains("kiro") {
        return cleaned;
    }
    cleaned
        .split(' ')
        .map(|word| {
            if word.eq_ignore_ascii_case("KIRO") {
                "Kiro".to_owned()
            } else {
                let lower = word.to_ascii_lowercase();
                let mut characters = lower.chars();
                match characters.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The tier without a redundant leading "Kiro ".
fn plan_tier(display: &str) -> String {
    let stripped = display
        .strip_prefix("Kiro ")
        .or_else(|| display.strip_prefix("kiro "))
        .map(str::trim)
        .unwrap_or("");
    if stripped.is_empty() {
        display.to_owned()
    } else {
        stripped.to_owned()
    }
}

/// A reset date: `YYYY-MM-DD` at midnight, or `MM/DD` rolled forward.
pub(crate) fn parse_reset_date(raw: &str, now_ms: i64) -> Option<String> {
    use chrono::Datelike as _;
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains('-') {
        return super::date_or_instant(value);
    }
    let (month, day) = value.split_once('/')?;
    let month = month.trim().parse::<u32>().ok()?;
    let day = day.trim().parse::<u32>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let now = chrono::DateTime::from_timestamp_millis(now_ms)?;
    let year = now.year();
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let midnight = date.and_hms_opt(0, 0, 0)?;
    let date = if midnight > now.naive_utc() {
        midnight
    } else {
        chrono::NaiveDate::from_ymd_opt(year + 1, month, day)?.and_hms_opt(0, 0, 0)?
    };
    Some(
        chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(date, chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

/// The `█ n%` meter.
fn percent_bar(text: &str) -> Option<f64> {
    for (index, _) in text.match_indices('%') {
        let before = &text[..index];
        let trimmed = before.trim_end();
        let start = trimmed
            .rfind(|character: char| !character.is_ascii_digit())
            .map(|position| position + 1)
            .unwrap_or(0);
        let digits = &trimmed[start..];
        if digits.is_empty() || !before[..start].contains('█') {
            continue;
        }
        if let Ok(percent) = digits.parse::<f64>() {
            return Some(percent);
        }
    }
    None
}

/// The `(n of m covered` pair.
fn parse_covered(text: &str) -> Option<(f64, f64)> {
    let start = text.find(" of ")?;
    let used = trailing_number(&text[..start])?;
    let (total, _) = leading_number(text[start + 4..].trim_start())?;
    (total > 0.0).then_some((used, total))
}

/// A `used/total` pair immediately before `marker`.
fn ratio_before(text: &str, marker: &str) -> Option<(f64, f64)> {
    for (index, _) in text.match_indices(marker) {
        let window = text[..index].trim_end();
        let Some(slash) = window.rfind('/') else {
            continue;
        };
        let Some(total) = leading_number(window[slash + 1..].trim_start()).map(|(total, _)| total)
        else {
            continue;
        };
        let Some(used) = trailing_number(&window[..slash]) else {
            continue;
        };
        if total > 0.0 {
            return Some((used, total));
        }
    }
    None
}

/// A `used/total` pair immediately after `marker`.
fn ratio_after(text: &str, marker: &str) -> Option<(f64, f64)> {
    let start = text.find(marker)? + marker.len();
    let rest = text[start..].trim_start();
    let (used, rest) = leading_number(rest)?;
    let rest = rest.trim_start().strip_prefix('/')?.trim_start();
    let (total, _) = leading_number(rest)?;
    (total > 0.0).then_some((used, total))
}

/// The bonus block, when its label is present.
fn parse_bonus(text: &str) -> Option<(f64, f64, Option<i64>)> {
    if !text.to_ascii_lowercase().contains("bonus credits") {
        return None;
    }
    // The boxed layout splits the label from its number, so the distinctive
    // "X/Y credits used" suffix is anchored first.
    let pair =
        ratio_before(text, "credits used").or_else(|| ratio_after(text, "Bonus credits:"))?;
    let expiry = text
        .split("expires in ")
        .nth(1)
        .and_then(leading_number)
        .map(|(days, _)| days as i64);
    Some((pair.0, pair.1, expiry))
}

/// The overage block, only when it is enabled.
fn parse_overages(text: &str) -> Option<(Option<f64>, Option<f64>)> {
    let status = text
        .lines()
        .find(|line| line.to_ascii_lowercase().contains("overages:"))?
        .split_once(':')?
        .1
        .trim();
    if !status.to_ascii_lowercase().starts_with("enabled") {
        return None;
    }
    let credits = text
        .split("Credits used:")
        .nth(1)
        .and_then(|rest| leading_number(rest.trim_start()))
        .map(|(value, _)| value);
    let cost = text
        .split("cost:")
        .nth(1)
        .and_then(|rest| leading_number(rest.trim_start().trim_start_matches('$')))
        .map(|(value, _)| value);
    Some((credits, cost))
}

/// A parsed `/usage` report.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Report {
    pub plan: String,
    pub managed: bool,
    /// `None` for a managed plan that legitimately has no quota.
    pub meter: Option<Meter>,
    pub resets_at: Option<String>,
    pub bonus: Option<(f64, f64, Option<i64>)>,
    pub overage: Option<(Option<f64>, Option<f64>)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Meter {
    pub percent: f64,
    pub used: f64,
    pub total: f64,
}

/// `parseKiroUsage`: the report, or the status the text earns.
pub(crate) fn parse_report(raw: &str, now_ms: i64) -> Result<Report, LimitStatus> {
    let stripped = strip_ansi(raw);
    let lowered = stripped.to_ascii_lowercase();
    if LOGIN_MARKERS.iter().any(|marker| lowered.contains(marker)) {
        return Err(LimitStatus::NotConfigured);
    }
    if stripped.trim().is_empty() {
        return Err(LimitStatus::Unavailable);
    }
    if lowered.contains("could not retrieve usage information") {
        return Err(LimitStatus::Unavailable);
    }

    let (plan, matched_new_format) = parse_plan_name(&stripped);
    let managed =
        lowered.contains("managed by admin") || lowered.contains("managed by organization");

    let mut percent = percent_bar(&stripped);
    let matched_percent = percent.is_some();
    let covered = parse_covered(&stripped);
    let (used, total) = covered.unwrap_or((0.0, 50.0));
    if percent.is_none()
        && let Some((used, total)) = covered
        && total > 0.0
    {
        percent = Some((used / total) * 100.0);
    }

    if matched_new_format && managed && !matched_percent && covered.is_none() {
        // A managed plan exposes a plan name but no quota, which is an answer.
        return Ok(Report {
            plan: display_plan_name(&plan),
            managed: true,
            meter: None,
            resets_at: None,
            bonus: None,
            overage: None,
        });
    }
    let Some(percent) = percent else {
        return Err(LimitStatus::Unavailable);
    };

    let reset_raw = stripped
        .split("resets on ")
        .nth(1)
        .map(|rest| {
            let rest = rest.trim_start();
            let end = rest
                .find(|character: char| {
                    !(character.is_ascii_digit() || character == '-' || character == '/')
                })
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .unwrap_or("");
    Ok(Report {
        plan: display_plan_name(&plan),
        managed,
        meter: Some(Meter {
            percent: percent.clamp(0.0, 100.0),
            used,
            total,
        }),
        resets_at: parse_reset_date(reset_raw, now_ms),
        bonus: parse_bonus(&stripped),
        overage: parse_overages(&stripped),
    })
}

/// An absolute path to `kiro-cli`, from the override, `PATH`, or a known
/// install location.
///
/// A filesystem check only: nothing is spawned, so "not installed" stays cheap
/// and reports `notConfigured` instead of an error.
fn find_cli() -> Option<String> {
    if let Ok(explicit) = std::env::var("TOKEN_MONITOR_KIRO_COMMAND") {
        let explicit = explicit.trim().to_owned();
        if !explicit.is_empty() {
            return Some(explicit);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("kiro-cli");
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    let home = std::env::var_os("HOME")?;
    let candidate = std::path::PathBuf::from(home).join(".local/bin/kiro-cli");
    candidate
        .is_file()
        .then(|| candidate.to_string_lossy().into_owned())
}

/// The environment `kiro-cli` needs to print its report.
fn cli_env() -> Vec<(String, String)> {
    vec![("TERM".to_owned(), "xterm-256color".to_owned())]
}

/// Run one fixed argv and return the report text.
///
/// Bounded three ways: a fixed argv with no interpolated input, stdin from
/// `/dev/null` so a prompt cannot block, and the probe deadline, after which the
/// child is killed. Both streams are captured because the CLI has printed the
/// report to stderr and still exited non-zero.
fn run_cli(
    binary: &str,
    args: &[&str],
    deadline: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, LimitStatus> {
    use std::io::Read as _;

    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in cli_env() {
        command.env(name, value);
    }
    // The child leads its own process group, so a timeout can terminate the
    // whole tree. A `kiro-cli` that spawns a helper (or is a wrapper script)
    // otherwise leaves that helper holding the pipes open, and the reader
    // threads would never finish.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            LimitStatus::NotConfigured
        } else {
            LimitStatus::Unavailable
        }
    })?;
    let pid = child.id();

    // Drain both pipes on helper threads so neither can fill and block the
    // child while it is still running.
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });

    // Poll the child against the deadline. Termination goes through this owned
    // handle and its process group, never a bare pid, so a recycled pid can
    // never be signalled.
    let started = std::time::Instant::now();
    let poll = Duration::from_millis(20);
    let mut timed_out = false;
    let mut failed = false;
    let mut cancelled_early = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                // A cancellation ends the wait as promptly as the deadline does,
                // which is what makes this lane cancellable mid-run rather than
                // only between fallback attempts.
                if cancelled() {
                    cancelled_early = true;
                    break;
                }
                if started.elapsed() >= deadline {
                    timed_out = true;
                    break;
                }
                std::thread::sleep(poll);
            }
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    if timed_out || failed || cancelled_early {
        // The child is still running here, so its pid is still ours. Killing the
        // whole group closes every writer of the pipes.
        terminate(&mut child, pid);
        // The readers are deliberately **not** joined: a descendant that escaped
        // the process group could still hold the pipes open, and the deadline
        // must not then be spent waiting on it. They exit when the last writer
        // closes, and nothing here needs their bytes.
        return Err(LimitStatus::Unavailable);
    }
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();

    // A report on either stream counts: the CLI has printed it to stderr and
    // still exited non-zero before.
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    if !stdout.trim().is_empty() {
        Ok(stdout)
    } else if !stderr.trim().is_empty() {
        Ok(stderr)
    } else {
        Err(LimitStatus::Unavailable)
    }
}

/// Terminate a child and the process group it leads.
#[cfg(unix)]
fn terminate(child: &mut std::process::Child, pid: u32) {
    // `--` ends option parsing, so the negative pid is read as a process group
    // rather than as another flag (`kill -KILL -1234` is not valid).
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn terminate(child: &mut std::process::Child, pid: u32) {
    // `taskkill /T` walks the tree, which is the Windows equivalent.
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// `isKiroV2UsageSummary`: a plan line with no meter, the collapsed shape.
fn is_collapsed_summary(text: &str) -> bool {
    let stripped = strip_ansi(text);
    let collapsed = stripped.lines().any(|line| {
        line.contains("Plan:") && line.contains('|') && line.contains("usage breakdown")
    });
    collapsed && !stripped.contains('█') && !stripped.contains(" covered")
}

/// Whether the CLI rejected `--agent-engine`.
fn rejected_engine_flag(text: &str) -> bool {
    let stripped = strip_ansi(text).to_ascii_lowercase();
    stripped.contains("unexpected argument")
        || stripped.contains("unrecognized option")
        || stripped.contains("unknown option")
        || stripped.contains("cannot be used with --agent-engine")
}

/// The reference's retry ladder: one binary, one deadline, fixed argv.
fn run_report(ctx: &ProbeContext<'_>) -> Result<String, LimitStatus> {
    let binary = find_cli().ok_or(LimitStatus::NotConfigured)?;
    let deadline = ctx.deadline.deadline();
    let cancelled = || ctx.is_cancelled();
    let mut text = run_cli(&binary, &V2_ARGS, deadline, &cancelled)?;
    if ctx.is_cancelled() {
        return Err(LimitStatus::Unavailable);
    }
    if rejected_engine_flag(&text) {
        text = run_cli(&binary, &PLAIN_ARGS, deadline, &cancelled)?;
    }
    if is_collapsed_summary(&text) {
        if ctx.is_cancelled() {
            return Err(LimitStatus::Unavailable);
        }
        text = run_cli(&binary, &V1_ARGS, deadline, &cancelled)?;
    }
    Ok(text)
}

/// The windows a report produces.
fn report_windows(report: &Report, now_ms: i64) -> Vec<Window> {
    let mut windows = Vec::new();
    if let Some(meter) = report.meter {
        let mut window = Window::new(crate::limits::window::WindowKind::Billing);
        window.label = Some("Credits".to_owned());
        window.used_percent = Some((meter.percent * 1000.0).round() / 1000.0);
        window.used = Some(meter.used);
        window.limit = Some(meter.total);
        window.resets_at = report.resets_at.clone();
        if report.resets_at.is_some() {
            window.boundary_kind = Some(BoundaryKind::Reset);
        }
        windows.push(window);
    }
    if let Some((used, total, expiry_days)) = report.bonus {
        let mut window = Window::new(crate::limits::window::WindowKind::Billing);
        window.label = Some("Bonus".to_owned());
        window.used_percent = Some((((used / total) * 100.0) * 1000.0).round() / 1000.0);
        window.used = Some(used);
        window.limit = Some(total);
        window.resets_at = expiry_days.and_then(|days| {
            chrono::DateTime::from_timestamp_millis(now_ms + days * DAY_MS)
                .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        });
        if window.resets_at.is_some() {
            window.boundary_kind = Some(BoundaryKind::Expiry);
        }
        windows.push(window);
    }
    // Overage is a value, not a quota percentage, so it rides as a meterless
    // note row: the estimated cost as the value, the credits used beside it.
    if let Some((credits, cost)) = report.overage
        && (credits.is_some() || cost.is_some())
    {
        let mut window = Window::new(crate::limits::window::WindowKind::Billing);
        window.label = Some("Overage".to_owned());
        window.show_meter = false;
        window.used = credits;
        window.remaining = cost;
        windows.push(window);
    }
    windows
}

/// One probe: the CLI report, mapped.
fn kiro_row(ctx: &ProbeContext<'_>) -> Attempt {
    let now_ms = ctx.effective_now_ms();
    let mut row = LimitsProvider::new("kiro", LimitStatus::Unavailable, LimitSource::Cli);
    row.updated_at = Some(ctx.updated_at_iso());
    row.account_key = hash_key(&["kiro", "default"]);

    let text = match run_report(ctx) {
        Ok(text) => text,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    match parse_report(&text, now_ms) {
        Ok(report) => {
            row.plan_label = plan_tier(&report.plan);
            row.account_label = plan_tier(&report.plan);
            row.windows = report_windows(&report, now_ms);
            row.status = LimitStatus::Ok;
        }
        Err(status) => row.status = status,
    }
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for KiroProvider {
    fn id(&self) -> &'static str {
        "kiro"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("cli", LimitSource::Cli, "providers/kiro/cli")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        KIRO_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        // The report is text, so it arrives as a JSON string.
        let text = payload.as_str()?;
        let now_ms = meta
            .updated_at
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms)
            .unwrap_or(1_794_744_000_000);
        let report = parse_report(text, now_ms).ok()?;
        let windows = report_windows(&report, now_ms);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("kiro", LimitStatus::Ok, LimitSource::Cli);
        row.plan_label = plan_tier(&report.plan);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn credential_ids(&self) -> Vec<String> {
        // The CLI owns its own sign-in, so nothing is stored for this lane: a
        // configured selection is what enables it.
        Vec::new()
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            let lane = self.credential_lane();
            return vec![super::failure(
                self.id(),
                LimitStatus::Unavailable,
                lane.source,
                ctx.meta,
            )];
        }
        vec![kiro_row(ctx)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    fn harness() -> Harness {
        Harness::new(&[], vec![])
    }

    const REPORT: &str =
        "Plan: Q Developer Pro\n\nUsage: ████████░░░░░░░░ 45%\nresets on 2026-12-01\n";

    #[test]
    fn a_report_maps_one_credits_window() {
        let report = parse_report(REPORT, 1_794_744_000_000).expect("report");
        assert_eq!(report.plan, "Q Developer Pro");
        let windows = report_windows(&report, 1_794_744_000_000);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label.as_deref(), Some("Credits"));
        assert_eq!(windows[0].used_percent, Some(45.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
        assert_eq!(windows[0].boundary_kind, Some(BoundaryKind::Reset));
    }

    #[test]
    fn the_ansi_sequences_are_stripped_before_parsing() {
        let with_ansi = "\u{1b}[32mPlan:\u{1b}[0m Q Developer Pro\n█░░ 20%\n";
        let report = parse_report(with_ansi, 0).expect("report");
        assert_eq!(report.meter.map(|meter| meter.percent), Some(20.0));
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}hi"), "hi");
        assert_eq!(strip_ansi("\u{1b}[1;31mred\u{1b}[0m"), "red");
    }

    #[test]
    fn a_signed_out_report_is_not_configured() {
        assert_eq!(
            parse_report("error: not logged in. Run kiro-cli login", 0),
            Err(LimitStatus::NotConfigured)
        );
    }

    #[test]
    fn an_empty_or_unrecognised_report_is_unavailable() {
        assert_eq!(parse_report("   ", 0), Err(LimitStatus::Unavailable));
        assert_eq!(
            parse_report("nothing useful", 0),
            Err(LimitStatus::Unavailable)
        );
        assert_eq!(
            parse_report("could not retrieve usage information", 0),
            Err(LimitStatus::Unavailable)
        );
    }

    #[test]
    fn the_covered_credits_shape_is_read() {
        let report = parse_report(
            "Plan: Kiro Pro\nUsage (12.5 of 50 covered by plan)\nresets on 12/01\n",
            1_794_744_000_000,
        )
        .expect("report");
        let meter = report.meter.expect("meter");
        assert_eq!(meter.used, 12.5);
        assert_eq!(meter.total, 50.0);
        assert_eq!(meter.percent, 25.0);
    }

    #[test]
    fn a_managed_plan_without_a_meter_is_an_answer() {
        let report = parse_report(
            "Plan: Q Developer Pro | 2 usage breakdowns\nManaged by admin\n",
            0,
        )
        .expect("report");
        assert!(report.managed);
        assert!(report.meter.is_none());
        assert!(report_windows(&report, 0).is_empty());
    }

    #[test]
    fn the_estimated_usage_header_names_the_plan() {
        let report = parse_report(
            "Estimated Usage | resets on 2026-06-01 | KIRO FREE\n████░░░░ 50%\n",
            0,
        )
        .expect("report");
        assert_eq!(report.plan, "Kiro Free");
        assert_eq!(plan_tier(&report.plan), "Free");
    }

    #[test]
    fn the_legacy_boxed_header_names_the_plan() {
        let (plan, matched_new) = parse_plan_name("| KIRO PRO |\n████ 10%");
        assert_eq!(plan, "KIRO PRO");
        assert!(!matched_new);
        assert_eq!(display_plan_name(&plan), "Kiro Pro");
    }

    #[test]
    fn a_bonus_block_becomes_an_expiry_window() {
        let text =
            "Plan: Kiro Pro\n████ 10%\nBonus credits: 5/20 credits used, expires in 10 days\n";
        let report = parse_report(text, 0).expect("report");
        let bonus = report.bonus.expect("bonus");
        assert_eq!((bonus.0, bonus.1), (5.0, 20.0));
        assert_eq!(bonus.2, Some(10));
        let windows = report_windows(&report, 0);
        let window = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Bonus"))
            .expect("bonus window");
        assert_eq!(window.used_percent, Some(25.0));
        assert_eq!(window.boundary_kind, Some(BoundaryKind::Expiry));
    }

    #[test]
    fn the_boxed_bonus_layout_is_read_from_its_suffix() {
        let text = "Plan: Kiro Pro\n████ 10%\n│ Bonus credits: │\n│ 7.5 / 30 credits used │\n";
        let report = parse_report(text, 0).expect("report");
        assert_eq!(
            report.bonus.map(|bonus| (bonus.0, bonus.1)),
            Some((7.5, 30.0))
        );
    }

    #[test]
    fn an_overage_block_is_a_note_only_when_enabled() {
        let text =
            "Plan: Kiro Pro\n████ 10%\nOverages: Enabled\nCredits used: 12\nEst. cost: 3.50 USD\n";
        let report = parse_report(text, 0).expect("report");
        assert_eq!(report.overage, Some((Some(12.0), Some(3.5))));
        let windows = report_windows(&report, 0);
        let overage = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Overage"))
            .expect("overage window");
        assert!(!overage.show_meter);

        let disabled = "Plan: Kiro Pro\n████ 10%\nOverages: Disabled\nCredits used: 12\n";
        assert_eq!(parse_report(disabled, 0).expect("report").overage, None);
    }

    #[test]
    fn a_reset_date_is_midnight_utc() {
        assert_eq!(
            parse_reset_date("2026-12-01", 0).as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn a_bare_month_day_rolls_to_the_next_year() {
        // 2026-11-15T12:00:00Z: 12/01 is still ahead this year.
        let ahead = parse_reset_date("12/01", 1_794_744_000_000).expect("ahead");
        assert!(ahead.starts_with("2026-12-01"), "{ahead}");
        // 01/02 has already passed, so it rolls to 2027.
        let behind = parse_reset_date("01/02", 1_794_744_000_000).expect("behind");
        assert!(behind.starts_with("2027-01-02"), "{behind}");
    }

    #[test]
    fn a_collapsed_summary_is_detected() {
        assert!(is_collapsed_summary(
            "Plan: Kiro Pro | 2 usage breakdowns\n"
        ));
        assert!(!is_collapsed_summary(
            "Plan: Kiro Pro | 2 usage breakdowns\n████ 10%\n"
        ));
        assert!(!is_collapsed_summary("Plan: Kiro Pro\n"));
    }

    #[test]
    fn a_rejected_engine_flag_is_detected() {
        assert!(rejected_engine_flag(
            "error: unexpected argument '--agent-engine' found"
        ));
        assert!(rejected_engine_flag(
            "error: --legacy-ui cannot be used with --agent-engine=v2"
        ));
        assert!(!rejected_engine_flag("Plan: Kiro Pro"));
    }

    #[test]
    fn no_cli_installed_is_not_configured() {
        // Without an override and with no binary on PATH, the lane reports
        // notConfigured without spawning anything.
        if std::env::var("TOKEN_MONITOR_KIRO_COMMAND").is_err() && find_cli().is_none() {
            let context = harness();
            let attempts = KIRO.probe_accounts(&context.context());
            assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        }
    }

    /// The spawn path, end to end, against a **fake** `kiro-cli`.
    ///
    /// Ignored by default because it sets a process-global environment variable
    /// and writes a script to the temp directory, which would collide with the
    /// other tests running in parallel. Run it explicitly on a Linux host:
    ///
    /// ```text
    /// cargo test --locked --no-default-features --lib \
    ///     kiro::tests::the_spawn_path_is_bounded_and_parses_a_report -- --ignored
    /// ```
    ///
    /// This is the only way this lane's process handling is proven; the
    /// fixture tests above exercise the parser, not the spawn.
    #[test]
    #[ignore = "spawns a fake CLI and sets a process-global env var"]
    fn the_spawn_path_is_bounded_and_parses_a_report() {
        let directory = std::env::temp_dir().join("token-monitor-kiro-fake");
        std::fs::create_dir_all(&directory).expect("temp dir");
        let binary = directory.join("kiro-cli");
        std::fs::write(
            &binary,
            "#!/usr/bin/env bash\nprintf '\\033[32mPlan:\\033[0m Q Developer Pro\\nUsage: \u{2588}\u{2588}\u{2588}\u{2588}\u{2591}\u{2591} 45%%\\nresets on 2026-12-01\\n'\n",
        )
        .expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        // SAFETY: this test is ignored by default, so it never races the others.
        unsafe { std::env::set_var("TOKEN_MONITOR_KIRO_COMMAND", &binary) };

        let context = harness();
        let attempts = KIRO.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.plan_label, "Q Developer Pro");
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].used_percent, Some(45.0));
        assert_eq!(
            row.windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );

        // A CLI that never answers must be killed at the deadline rather than
        // holding the probe open.
        let slow = directory.join("kiro-slow");
        std::fs::write(&slow, "#!/usr/bin/env bash\nsleep 600\n").expect("slow script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        unsafe { std::env::set_var("TOKEN_MONITOR_KIRO_COMMAND", &slow) };
        let mut short = harness();
        short.deadline = crate::limits::runtime::ProbeDeadline::new(600).expect("deadline");
        let started = std::time::Instant::now();
        let attempts = KIRO.probe_accounts(&short.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the deadline did not bound the wait"
        );

        // A cancellation mid-run ends the wait just as promptly, without waiting
        // for the deadline at all.
        unsafe { std::env::set_var("TOKEN_MONITOR_KIRO_COMMAND", &slow) };
        let mut cancelled = harness();
        // A generous deadline proves the cancellation, not the clock, ended it.
        cancelled.deadline = crate::limits::runtime::ProbeDeadline::new(60_000).expect("deadline");
        cancelled
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let started = std::time::Instant::now();
        let attempts = KIRO.probe_accounts(&cancelled.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "cancellation did not end the wait"
        );

        unsafe { std::env::remove_var("TOKEN_MONITOR_KIRO_COMMAND") };
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_cancelled_probe_makes_no_attempt() {
        let context = harness();
        context
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let attempts = KIRO.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn the_report_maps_through_normalize() {
        let payload = Value::String(REPORT.to_owned());
        let attempt = KIRO
            .normalize(&payload, &ProviderMeta::default())
            .expect("attempt");
        assert_eq!(attempt.provider.status, LimitStatus::Ok);
        assert_eq!(attempt.provider.windows.len(), 1);
        assert_eq!(attempt.provider.plan_label, "Q Developer Pro");
        assert_eq!(attempt.provider.source, LimitSource::Cli);
    }

    #[test]
    fn a_non_text_payload_maps_to_nothing() {
        assert!(
            KIRO.normalize(&serde_json::json!({ "usage": 1 }), &ProviderMeta::default())
                .is_none()
        );
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(KIRO.endpoint().provider, "kiro");
        assert_eq!(
            KIRO.credential_lane().credential_id("kiro"),
            KIRO.endpoint().credential_id()
        );
        assert_eq!(KIRO.credential_lane().source, LimitSource::Cli);
    }
}
