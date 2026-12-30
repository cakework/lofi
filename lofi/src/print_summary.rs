//! One machine-readable record of a print-mode run.
//!
//! Print mode streams assistant text and nothing else, so the numbers a
//! caller budgets on - tokens, cost, rounds, retries, stop reason, wall
//! time - are lost unless the run reports them itself.

use lofi_core::AgentEvent;
use lofi_error::{Error, Result};
use lofi_types::{RunModel, StopReason, Usage};

/// Outcome of the run as the terminal event named it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Status {
    /// No terminal event: the run ended before the turn settled.
    #[default]
    Incomplete,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a print-mode run reports about itself at exit. The consumer folds
/// every event of the run into this record, then writes it once.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrintSummary {
    model: Option<RunModel>,
    status: Status,
    error: Option<String>,
    stop_reason: Option<StopReason>,
    /// Provider rounds of the turn; a tool loop reports one per round.
    rounds: u64,
    tool_calls: u64,
    retries: u64,
    /// Every round's tokens added up: a round event reports one round, and
    /// the terminal event reports only the final round.
    usage: Usage,
    /// The turn's accumulated USD cost, as last reported.
    cost: f64,
    /// USD cost accumulated in earlier segments of this run before a
    /// `TurnContinue` reset the per-turn cost counter to zero.
    prior_cost: f64,
    /// Child spend, as deltas over the run.
    subagents: Usage,
    subagent_cost: f64,
    /// The session this run wrote or resumed; absent when it kept none.
    session: Option<String>,
    /// Counts the bash calls the shell policy held back, live from the
    /// executor. `None` before the executor exists.
    refusals: Option<lofi_core::RefusalCount>,
}

impl PrintSummary {
    /// Name the model the agent resolved, so a run that fails before its
    /// first round still says what it was going to use.
    pub(crate) fn set_model(&mut self, model: RunModel) {
        self.model = Some(model);
    }

    /// Name the session a driver resumes this run by.
    pub(crate) fn set_session(&mut self, id: String) {
        self.session = Some(id);
    }

    /// Follow the executor's refusal count, so a run that fails early still
    /// reports what the policy held back.
    pub(crate) fn watch_refusals(&mut self, refusals: lofi_core::RefusalCount) {
        self.refusals = Some(refusals);
    }

    /// Bash calls the shell policy held back so far.
    pub(crate) fn refused(&self) -> u64 {
        self.refusals
            .as_ref()
            .map_or(0, lofi_core::RefusalCount::get)
    }

    /// Reconcile the record with the error the run returned. A consumer
    /// write failure, the context cap, and a setup error have no terminal
    /// event of their own.
    pub(crate) fn note_error(&mut self, error: &str) {
        if self.error.is_none() {
            self.error = Some(error.to_string());
        }
        // A cancelled run stays cancelled; every other error failed it.
        if self.status != Status::Cancelled {
            self.status = Status::Failed;
        }
    }

    pub(crate) fn note(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TurnContinue => {
                self.prior_cost = self.cost;
            }
            AgentEvent::RoundUsage { cost, usage } => {
                self.rounds += 1;
                add_usage(&mut self.usage, usage);
                self.cost = self.prior_cost + *cost;
            }
            AgentEvent::ToolStart { .. } => self.tool_calls += 1,
            AgentEvent::RetryStart { .. } => self.retries += 1,
            AgentEvent::SubagentUsage { cost, usage } => {
                self.subagent_cost += cost;
                add_usage(&mut self.subagents, usage);
            }
            AgentEvent::TurnEnd {
                model,
                cost,
                stop_reason,
                ..
            } => {
                self.model = Some(model.clone());
                self.status = Status::Completed;
                self.cost = self.prior_cost + *cost;
                self.stop_reason = *stop_reason;
            }
            AgentEvent::TurnFailed {
                model, error, cost, ..
            } => {
                self.model = Some(model.clone());
                self.status = Status::Failed;
                self.cost = self.prior_cost + *cost;
                self.error = Some(error.clone());
            }
            AgentEvent::TurnCancelled { model, cost, .. } => {
                self.model = Some(model.clone());
                self.status = Status::Cancelled;
                self.cost = self.prior_cost + *cost;
            }
            // The turn stopped at the context cap without settling: the
            // record keeps the spend so far, and names the run complete only
            // when the model had already stopped on its own.
            AgentEvent::ContextPressure { resume, cost, .. } => {
                self.cost = self.prior_cost + *cost;
                // A turn that stopped on its own had nothing left to continue:
                // the cap only kept its kept context from being compacted, and
                // the run is complete. A turn that asked to resume continues
                // after compaction or fails if compaction is ineligible.
                if !resume {
                    self.status = Status::Completed;
                }
            }
            AgentEvent::Error(message) => {
                self.status = Status::Failed;
                self.error = Some(message.clone());
            }
            _ => {}
        }
    }

    /// The record as JSON. `wall_ms` is the whole run: it covers a setup
    /// failure and a run that ended without a terminal event as well.
    pub(crate) fn record(&self, wall_ms: u64) -> serde_json::Value {
        let model = self.model.as_ref().map(model_json);
        // The stop names itself when nothing else failed the run; a later
        // failure keeps its own error, which the record exists to carry.
        let error = self.error.clone();
        serde_json::json!({
            "ok": self.status == Status::Completed,
            "status": self.status.as_str(),
            "model": model,
            "rounds": self.rounds,
            "tool_calls": self.tool_calls,
            "retries": self.retries,
            "usage": usage_json(&self.usage, None),
            "cost": self.cost,
            "subagents": usage_json(&self.subagents, Some(self.subagent_cost)),
            "stop_reason": stop_reason_json(self.stop_reason),
            "session": self.session,
            // The policy can degrade a patch without failing the run, so the
            // count is part of the record a caller gates on.
            "refused_commands": self.refused(),
            "duration_ms": wall_ms,
            "error": error,
        })
    }

    /// Write the record as one JSON line into the file opened at startup.
    pub(crate) fn write(&self, file: &mut std::fs::File, wall_ms: u64) -> Result<()> {
        let mut line = serde_json::to_vec(&self.record(wall_ms))
            .map_err(|error| Error::State(format!("encode the run summary: {error}")))?;
        line.push(b'\n');
        // to_writer makes many small writes to the unbuffered file; one
        // buffer makes a half-written record after a signal rare.
        std::io::Write::write_all(file, &line)?;
        Ok(())
    }
}

/// One round reports its own tokens; the record adds every round up.
fn add_usage(total: &mut Usage, usage: &Usage) {
    total.input_tokens += usage.input_tokens;
    total.output_tokens += usage.output_tokens;
    total.cache_read_tokens += usage.cache_read_tokens;
    total.cache_write_tokens += usage.cache_write_tokens;
}

/// The model object of the record. The print stream reuses it, so a caller
/// parses one shape.
pub(crate) fn model_json(model: &RunModel) -> serde_json::Value {
    serde_json::json!({
        "provider": model.provider,
        "id": model.id,
        "selected": model.selected,
        "thinking": model.thinking.as_str(),
        "service_tier": model.service_tier.as_str(),
    })
}

/// The stop reason as the record names it, `null` when none was reported.
pub(crate) fn stop_reason_json(reason: Option<StopReason>) -> serde_json::Value {
    reason
        .and_then(|reason| serde_json::to_value(reason).ok())
        .unwrap_or_default()
}

/// The usage object of the record, with `cost` only where the record nests
/// one. The print stream reuses it, so a caller parses one shape.
pub(crate) fn usage_json(usage: &Usage, cost: Option<f64>) -> serde_json::Value {
    let mut out = serde_json::json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
    });
    if let Some(cost) = cost {
        out["cost"] = serde_json::json!(cost);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary() -> PrintSummary {
        let mut summary = PrintSummary::default();
        summary.set_model(model());
        summary
    }

    fn model() -> RunModel {
        RunModel {
            provider: "p".to_string(),
            id: "m".to_string(),
            selected: "m".to_string(),
            ..RunModel::default()
        }
    }

    #[test]
    fn the_record_folds_rounds_tools_retries_and_child_spend() {
        let mut summary = summary();
        summary.note(&AgentEvent::RoundUsage {
            cost: 0.5,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 4,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::RoundUsage {
            cost: 0.75,
            usage: Usage {
                input_tokens: 20,
                cache_read_tokens: 5,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::ToolStart {
            id: "1".to_string(),
            name: "exec".to_string(),
        });
        summary.note(&AgentEvent::RetryStart {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 100,
            error: "transient".to_string(),
        });
        summary.note(&AgentEvent::SubagentUsage {
            cost: 0.25,
            usage: Usage {
                input_tokens: 7,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::TurnEnd {
            model: model(),
            elapsed_ms: 1234,
            cost: 0.75,
            usage: Usage::default(),
            stop_reason: Some(StopReason::EndTurn),
            safety_stop: false,
        });

        let record = summary.record(9999);
        assert_eq!(record["ok"], json!(true), "{record}");
        assert_eq!(record["status"], json!("completed"), "{record}");
        assert_eq!(record["model"]["id"], json!("m"), "{record}");
        assert_eq!(record["rounds"], json!(2), "{record}");
        assert_eq!(record["tool_calls"], json!(1), "{record}");
        assert_eq!(record["retries"], json!(1), "{record}");
        assert_eq!(record["usage"]["input_tokens"], json!(30), "{record}");
        assert_eq!(record["usage"]["output_tokens"], json!(4), "{record}");
        assert_eq!(record["usage"]["cache_read_tokens"], json!(5), "{record}");
        assert_eq!(record["cost"], json!(0.75), "{record}");
        assert_eq!(record["subagents"]["input_tokens"], json!(7), "{record}");
        assert_eq!(record["subagents"]["cost"], json!(0.25), "{record}");
        assert_eq!(record["stop_reason"], json!("end_turn"), "{record}");
        assert_eq!(
            record["duration_ms"],
            json!(9999),
            "the record covers the whole run, not just the turn: {record}"
        );
        assert_eq!(record["error"], serde_json::Value::Null, "{record}");
        assert_eq!(
            record["session"],
            serde_json::Value::Null,
            "a run that kept no transcript names no session: {record}"
        );
    }

    #[test]
    fn the_record_names_the_session_a_driver_resumes_by() {
        let mut summary = summary();
        summary.set_session("abc123".to_string());
        summary.note(&AgentEvent::TurnEnd {
            model: model(),
            elapsed_ms: 10,
            cost: 0.1,
            usage: Usage::default(),
            stop_reason: Some(StopReason::EndTurn),
            safety_stop: false,
        });

        let record = summary.record(20);
        assert_eq!(record["session"], json!("abc123"), "{record}");
    }

    #[test]
    fn a_failed_run_records_its_error_and_the_wall_time() {
        let mut summary = summary();
        summary.note(&AgentEvent::TurnFailed {
            model: model(),
            elapsed_ms: 0,
            error: "boom".to_string(),
            cost: 0.1,
            usage: Usage::default(),
        });

        let record = summary.record(4321);
        assert_eq!(record["ok"], json!(false), "{record}");
        assert_eq!(record["status"], json!("failed"), "{record}");
        assert_eq!(record["error"], json!("boom"), "{record}");
        assert_eq!(record["duration_ms"], json!(4321), "{record}");
    }

    #[test]
    fn an_error_the_turn_never_named_fails_the_record() {
        let mut summary = summary();
        summary.note(&AgentEvent::TurnEnd {
            model: model(),
            elapsed_ms: 12,
            cost: 0.4,
            usage: Usage::default(),
            stop_reason: Some(StopReason::EndTurn),
            safety_stop: false,
        });
        // A broken stdout pipe fails the run after the turn settled.
        summary.note_error("write the stream: broken pipe");

        let record = summary.record(30);
        assert_eq!(record["ok"], json!(false), "{record}");
        assert_eq!(record["status"], json!("failed"), "{record}");
        assert_eq!(
            record["error"],
            json!("write the stream: broken pipe"),
            "{record}"
        );
        assert_eq!(record["cost"], json!(0.4), "{record}");
        assert_eq!(record["duration_ms"], json!(30), "{record}");
    }

    #[test]
    fn a_cancelled_run_keeps_its_status() {
        let mut summary = summary();
        summary.note(&AgentEvent::TurnCancelled {
            model: model(),
            elapsed_ms: 5,
            cost: 0.1,
            usage: Usage::default(),
        });
        summary.note_error("interrupted");

        let record = summary.record(0);
        assert_eq!(record["status"], json!("cancelled"), "{record}");
        assert_eq!(record["error"], json!("interrupted"), "{record}");
    }

    #[test]
    fn a_stop_at_the_context_cap_reports_a_completed_run() {
        let mut summary = summary();
        summary.note(&AgentEvent::ContextPressure {
            resume: false,
            elapsed_ms: 40,
            cost: 0.3,
            usage: Usage::default(),
        });

        let record = summary.record(40);
        assert_eq!(record["ok"], json!(true), "{record}");
        assert_eq!(record["status"], json!("completed"), "{record}");
        assert_eq!(record["error"], json!(null), "{record}");
    }

    #[test]
    fn a_run_that_never_settled_reports_incomplete() {
        let mut summary = summary();
        summary.note(&AgentEvent::RoundUsage {
            cost: 0.2,
            usage: Usage::default(),
        });

        let record = summary.record(10);
        assert_eq!(record["ok"], json!(false), "{record}");
        assert_eq!(record["status"], json!("incomplete"), "{record}");
        assert_eq!(record["rounds"], json!(1), "{record}");
    }

    #[test]
    fn continuation_after_context_pressure_accumulates_cost() {
        let mut summary = summary();
        summary.note(&AgentEvent::RoundUsage {
            cost: 0.05,
            usage: Usage {
                input_tokens: 500,
                output_tokens: 50,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::ContextPressure {
            resume: true,
            elapsed_ms: 20,
            cost: 0.05,
            usage: Usage {
                input_tokens: 500,
                output_tokens: 50,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::TurnContinue);
        summary.note(&AgentEvent::RoundUsage {
            cost: 0.03,
            usage: Usage {
                input_tokens: 200,
                output_tokens: 25,
                ..Usage::default()
            },
        });
        summary.note(&AgentEvent::TurnEnd {
            model: model(),
            elapsed_ms: 15,
            cost: 0.03,
            usage: Usage {
                input_tokens: 200,
                output_tokens: 25,
                ..Usage::default()
            },
            stop_reason: Some(StopReason::EndTurn),
            safety_stop: false,
        });

        let record = summary.record(35);
        assert_eq!(record["ok"], json!(true), "{record}");
        assert_eq!(record["status"], json!("completed"), "{record}");
        assert_eq!(record["rounds"], json!(2), "{record}");
        assert_eq!(record["usage"]["input_tokens"], json!(700), "{record}");
        assert_eq!(record["usage"]["output_tokens"], json!(75), "{record}");
        let cost = record["cost"].as_f64().unwrap();
        assert!((cost - 0.08).abs() < 1e-9, "expected 0.08, got {cost}");
    }
}
