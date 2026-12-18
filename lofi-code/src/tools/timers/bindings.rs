//! `QuickJS` tool bindings for the sandbox clock: `lofi.sleep` waits
//! inside the exec, `lofi.notifyAt`/`lofi.notifyEvery` schedule wake-up
//! notices on the session registry, and `lofi.notifyCancel` drops the
//! caller's pending ones.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use lofi_error::{Error, Result};

use crate::tools::{wait_for_cancel, BuiltinTools, JobInfo};

/// Longest `lofi.sleep`. A longer pause belongs to `notifyAt`, which wakes
/// the agent later without holding the exec open.
const MAX_SLEEP_SECS: f64 = 86_400.0;

/// Shortest `notifyEvery` interval. A shorter one would queue a notice on
/// every host poll and starve the turn it keeps waking.
pub(super) const MIN_NOTIFY_EVERY: Duration = Duration::from_secs(1);

/// Longest wake-up message carried in a notice.
const MAX_MESSAGE_CHARS: usize = 500;

/// Maximum pending timers one subagent may hold. Bounds a runaway child
/// without capping the session's own timers, mirroring the job cap.
pub(super) const MAX_TIMERS_PER_OWNER: usize = 16;

impl BuiltinTools {
    pub async fn sleep(&self, seconds: Value, options: Option<Value>) -> Result<Value> {
        let secs = seconds
            .as_f64()
            .ok_or_else(|| Error::Tool("sleep: 'seconds' must be a number".into()))?;
        if !secs.is_finite() || secs < 0.0 {
            return Err(Error::Tool(
                "sleep: 'seconds' must be a non-negative number".into(),
            ));
        }
        if secs > MAX_SLEEP_SECS {
            return Err(Error::Tool(format!(
                "sleep: 'seconds' must be at most {} (one day); use notifyAt for longer waits",
                MAX_SLEEP_SECS as u64
            )));
        }
        let steer = parse_sleep_options(options)?;
        let duration = Duration::from_secs_f64(secs);
        if duration.is_zero() {
            return Ok(json!({ "ok": true }));
        }
        if steer {
            let live = self.live_work();
            if !live.jobs.is_empty() || !live.subagents.is_empty() {
                let refusal =
                    crate::policy::refusal(&live.refusal_hint(), crate::policy::SLEEP_OPT_OUT);
                return Err(Error::Tool(refusal));
            }
        }
        let deadline = tokio::time::Instant::now() + duration;
        // Waking at the call deadline lets the guest unwind before the host drops it.
        let wall = self.clock.instant();
        let cancel = self.cancel.clone();
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {}
            () = crate::tools::bash::wait_until(wall) => {
                return Err(Error::Tool("sleep: the call's time ran out".into()));
            }
            () = async {
                match &cancel {
                    Some(cancel) => wait_for_cancel(cancel).await,
                    None => std::future::pending().await,
                }
            } => {
                return Err(Error::Tool("sleep: run cancelled".into()));
            }
        }
        Ok(json!({ "ok": true }))
    }

    fn live_work(&self) -> LiveWork {
        let jobs = self
            .session
            .jobs
            .running_jobs_owned_by(self.session.job_owner.as_deref());
        let subagents = self
            .live_subagents
            .as_ref()
            .map_or_default(|live_subagents| live_subagents());
        LiveWork { jobs, subagents }
    }

    /// `lofi.notifyAt(at, message?)`: queue a one-shot wake-up notice for
    /// the RFC 3339 timestamp `at`. A timestamp in the past fires on the
    /// next host poll.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when `at` is not a parseable RFC 3339
    /// timestamp or `message` is not a string within [`MAX_MESSAGE_CHARS`].
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn notify_at(&self, at: Value, message: Option<Value>) -> Result<Value> {
        let at = at
            .as_str()
            .ok_or_else(|| Error::Tool("notifyAt: 'at' must be a timestamp string".into()))?;
        let message = parse_message("notifyAt", message)?;
        let at_time = parse_timestamp(at).ok_or_else(|| {
            Error::Tool(
                "notifyAt: 'at' must be an RFC 3339 timestamp like 2026-01-01T09:00:00+00:00"
                    .into(),
            )
        })?;
        if !self.timer_slot_available() {
            return Ok(timer_cap_reached());
        }
        let id = self.session.timers.schedule_at(
            self.session.job_owner.as_deref(),
            at_time,
            message.clone(),
        );
        Ok(json!({
            "ok": true,
            "id": lofi_types::short_id(id),
            "at": at,
            "message": message
        }))
    }

    /// `lofi.notifyEvery(every, message?)`: queue a repeating wake-up
    /// notice, first firing one `every` duration from now and re-armed past
    /// each fire. `every` is a duration like `5m` or `1h30m`; every segment
    /// carries a unit (`ms`, `s`, `m`, `h`, `d`).
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when `every` is not a parseable duration at
    /// least [`MIN_NOTIFY_EVERY`] long, or `message` is not a string within
    /// [`MAX_MESSAGE_CHARS`].
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn notify_every(&self, every: Value, message: Option<Value>) -> Result<Value> {
        let every = every
            .as_str()
            .ok_or_else(|| Error::Tool("notifyEvery: 'every' must be a duration string".into()))?;
        let message = parse_message("notifyEvery", message)?;
        let interval = parse_duration(every).ok_or_else(|| {
            Error::Tool("notifyEvery: 'every' must be a duration like 5m or 1h30m".into())
        })?;
        if interval < MIN_NOTIFY_EVERY {
            return Err(Error::Tool(
                "notifyEvery: 'every' must be at least 1s".into(),
            ));
        }
        if !self.timer_slot_available() {
            return Ok(timer_cap_reached());
        }
        let id = self.session.timers.schedule_every(
            self.session.job_owner.as_deref(),
            interval,
            message.clone(),
        );
        Ok(json!({
            "ok": true,
            "id": lofi_types::short_id(id),
            "every": every,
            "message": message
        }))
    }

    /// `lofi.notifyCancel()`: drop every pending `notifyAt` and
    /// `notifyEvery` of this caller, returning how many were cancelled.
    ///
    /// # Errors
    /// Cannot fail; the signature stays uniform with the other bindings.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn notify_cancel(&self, _args: Value) -> Result<Value> {
        let cancelled = self
            .session
            .timers
            .cancel_owner(self.session.job_owner.as_deref());
        Ok(json!({ "ok": true, "cancelled": cancelled }))
    }

    /// Subagent timers stay bounded; the session's own are uncapped here,
    /// matching the job cap.
    fn timer_slot_available(&self) -> bool {
        let Some(owner) = self.session.job_owner.as_deref() else {
            return true;
        };
        self.session.timers.pending_for(Some(owner)) < MAX_TIMERS_PER_OWNER
    }
}

struct LiveWork {
    jobs: Vec<JobInfo>,
    subagents: Vec<String>,
}

impl LiveWork {
    /// A job with `notify: false` cannot wake the turn after it ends.
    fn refusal_hint(&self) -> String {
        let count = self.jobs.len() + self.subagents.len();
        let verb = if count == 1 { "is" } else { "are" };
        let job_name = |job: &JobInfo| format!("job {}", lofi_types::short_id(job.id));
        let names = self
            .jobs
            .iter()
            .map(&job_name)
            .chain(self.subagents.iter().map(|id| format!("subagent {id}")))
            .collect::<Vec<_>>()
            .join(", ");
        let mut hint = format!("{names} {verb} still running.");
        if !self.subagents.is_empty() || self.jobs.iter().any(|job| job.notify) {
            hint.push_str(" End the turn and let the completion notice wake you.");
        }
        let silent_jobs = self
            .jobs
            .iter()
            .filter(|job| !job.notify)
            .map(job_name)
            .collect::<Vec<_>>();
        if !silent_jobs.is_empty() {
            let (has, sends) = if silent_jobs.len() == 1 {
                ("has", "sends")
            } else {
                ("have", "send")
            };
            let _ = write!(
                hint,
                " Read the log with lofi.jobRead for {}, which {has} notify: false and {sends} no completion notice.",
                silent_jobs.join(", "),
            );
        }
        hint
    }
}

fn parse_sleep_options(options: Option<Value>) -> Result<bool> {
    let Some(options) = options else {
        return Ok(true);
    };
    let Some(object) = options.as_object() else {
        return Err(Error::Tool(
            "sleep: the second argument must be an object like { steer: false }".into(),
        ));
    };
    let mut steer = true;
    for (key, value) in object {
        if key != "steer" {
            return Err(Error::Tool(format!("sleep: unknown option '{key}'")));
        }
        steer = value
            .as_bool()
            .ok_or_else(|| Error::Tool("sleep: 'steer' must be true or false".into()))?;
    }
    Ok(steer)
}

fn timer_cap_reached() -> Value {
    json!({
        "ok": false,
        "error": format!("subagent timer cap reached ({MAX_TIMERS_PER_OWNER} pending)"),
    })
}

fn parse_message(tool: &str, message: Option<Value>) -> Result<Option<String>> {
    let Some(message) = message else {
        return Ok(None);
    };
    if message.is_null() {
        return Ok(None);
    }
    let message = message
        .as_str()
        .ok_or_else(|| Error::Tool(format!("{tool}: 'message' must be a string")))?;
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(Error::Tool(format!(
            "{tool}: 'message' must be at most {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(Some(message.to_owned()))
}

/// Parse an RFC 3339 timestamp, accepting the offset with or without a
/// colon (`+0000` and `+00:00` are both accepted).
fn parse_timestamp(at: &str) -> Option<SystemTime> {
    let normalized = normalize_offset(at);
    let at: jiff::Timestamp = normalized.parse().ok()?;
    SystemTime::try_from(at).ok()
}

fn normalize_offset(at: &str) -> String {
    if at.len() < 5 {
        return at.to_owned();
    }
    let tail_start = at.len() - 5;
    let tail = &at.as_bytes()[tail_start..];
    if matches!(tail[0], b'+' | b'-') && tail[1..].iter().all(u8::is_ascii_digit) {
        let (head, mins) = at.split_at(tail_start + 3);
        return format!("{head}:{mins}");
    }
    at.to_owned()
}

/// Parse a duration like `5m`, `1h30m`, or `500ms`. Every segment carries
/// a unit: `ms`, `s`, `m`, `h`, or `d`.
fn parse_duration(text: &str) -> Option<Duration> {
    let mut rest = text;
    let mut total = Duration::ZERO;
    let mut seen = false;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let value: f64 = rest[..digits].parse().ok()?;
        // The bound keeps `mul_f64` below any Duration overflow.
        if !value.is_finite() || !(0.0..=1_000_000.0).contains(&value) {
            return None;
        }
        rest = &rest[digits..];
        let (unit, width) = if rest.starts_with("ms") {
            (Duration::from_millis(1), 2)
        } else {
            match rest.as_bytes().first()? {
                b's' => (Duration::from_secs(1), 1),
                b'm' => (Duration::from_mins(1), 1),
                b'h' => (Duration::from_hours(1), 1),
                b'd' => (Duration::from_hours(24), 1),
                _ => return None,
            }
        };
        rest = &rest[width..];
        total = total.checked_add(unit.mul_f64(value))?;
        seen = true;
    }
    seen.then_some(total)
}
