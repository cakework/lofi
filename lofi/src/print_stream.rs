//! The print-mode run as a stream of JSON objects, one per line.
//!
//! The text stream carries assistant text only, and the transcript lives
//! under the state directory, which a run in a container loses. The event
//! stream hands a caller the tool results, spend, and errors as they happen.

use lofi_core::AgentEvent;
use serde_json::{json, Value};

use crate::print_summary::{model_json, stop_reason_json, usage_json};

/// The event as one stream object, or `None` for an event the stream
/// leaves out.
#[allow(clippy::too_many_lines)]
pub(crate) fn encode(event: &AgentEvent) -> Option<Value> {
    let value = match event {
        AgentEvent::Text(text) => json!({ "type": "text", "text": text }),
        AgentEvent::Thinking(text) => json!({ "type": "thinking", "text": text }),
        AgentEvent::ToolStart { id, name } => {
            json!({ "type": "tool_start", "id": id, "name": name })
        }
        AgentEvent::ToolInput { id, code, label } => {
            json!({ "type": "tool_input", "id": id, "code": code, "label": label })
        }
        AgentEvent::ToolEnd {
            id,
            result,
            is_error,
            elapsed_ms,
            refused,
        } => json!({
            "type": "tool_end",
            "id": id,
            "status": tool_status(*is_error, *refused),
            "result": result,
            "elapsed_ms": elapsed_ms,
        }),
        AgentEvent::NativeToolStart {
            parent,
            id,
            name,
            args,
        } => json!({
            "type": "native_tool_start",
            "parent": parent,
            "id": id,
            "name": name,
            "args": args,
        }),
        AgentEvent::NativeToolEnd {
            parent,
            id,
            result,
            is_error,
        } => json!({
            "type": "native_tool_end",
            "parent": parent,
            "id": id,
            "result": result,
            "is_error": is_error,
        }),
        AgentEvent::RoundUsage { cost, usage } => json!({
            "type": "round",
            "usage": usage_json(usage, None),
            "cost": cost,
        }),
        AgentEvent::TurnEnd {
            model,
            elapsed_ms,
            cost,
            usage,
            stop_reason,
            safety_stop: _,
        } => json!({
            "type": "turn_end",
            "model": model_json(model),
            "usage": usage_json(usage, None),
            "cost": cost,
            "stop_reason": stop_reason_json(*stop_reason),
            "duration_ms": elapsed_ms,
        }),
        AgentEvent::TurnFailed {
            model,
            elapsed_ms,
            error,
            cost,
            ..
        } => json!({
            "type": "turn_failed",
            "model": model_json(model),
            "error": error,
            "cost": cost,
            "duration_ms": elapsed_ms,
        }),
        AgentEvent::TurnCancelled {
            model,
            elapsed_ms,
            cost,
            ..
        } => json!({
            "type": "turn_cancelled",
            "model": model_json(model),
            "cost": cost,
            "duration_ms": elapsed_ms,
        }),
        AgentEvent::RetryStart {
            attempt,
            max_attempts,
            delay_ms,
            error,
        } => json!({
            "type": "retry",
            "attempt": attempt,
            "max_attempts": max_attempts,
            "delay_ms": delay_ms,
            "error": error,
        }),
        AgentEvent::Error(message) => error(message),
        AgentEvent::Notice(message) => json!({ "type": "notice", "message": message }),
        // Items carry the base-36 handle: the raw u64 is above 2^53, so a
        // JavaScript or jq consumer would round it.
        AgentEvent::TodoUpdated { items } => json!({
            "type": "todo",
            "items": items.iter().map(lofi_types::TodoItem::to_json).collect::<Vec<_>>(),
        }),
        AgentEvent::ThinkingEnd { .. }
        | AgentEvent::ToolInputDelta { .. }
        | AgentEvent::ContextPressure { .. }
        | AgentEvent::ContextReported { .. }
        | AgentEvent::RoundCommitted { .. }
        | AgentEvent::TurnCommitted { .. }
        | AgentEvent::TurnUsage { .. }
        | AgentEvent::SubagentUsage { .. }
        | AgentEvent::ModelReported { .. }
        | AgentEvent::RetryEnd { .. }
        | AgentEvent::RunStart
        | AgentEvent::Prompt { .. }
        | AgentEvent::TurnContinue
        | AgentEvent::Compaction { .. }
        | AgentEvent::UserShellStart { .. }
        | AgentEvent::UserShellDelta(_)
        | AgentEvent::UserShell { .. } => return None,
    };
    Some(value)
}

/// The outcome of a finished call: `refused` when the shell policy held a
/// command back during it, else `error` or `ok`.
///
/// The result cannot tell a refusal apart. `lofi.bash` hands the script a
/// `blocked` value, which the script may return, rewrite, or drop, so the
/// call still ends without `is_error`. A steering refusal reports `blocked`
/// too, but it is not a policy refusal, so its call stays `ok`.
fn tool_status(is_error: bool, refused: bool) -> &'static str {
    if refused {
        "refused"
    } else if is_error {
        "error"
    } else {
        "ok"
    }
}

/// An error the run reports, whether or not an event of the turn carried it.
pub(crate) fn error(message: &str) -> Value {
    json!({ "type": "error", "message": message })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::print_summary::PrintSummary;
    use lofi_types::{RunModel, StopReason, Usage};

    fn model() -> RunModel {
        RunModel {
            provider: "p".to_string(),
            id: "m".to_string(),
            selected: "m".to_string(),
            ..RunModel::default()
        }
    }

    fn usage() -> Usage {
        Usage {
            input_tokens: 10,
            output_tokens: 4,
            cache_read_tokens: 2,
            cache_write_tokens: 1,
        }
    }

    fn tool_start(id: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            id: id.to_string(),
            name: "exec".to_string(),
        }
    }

    fn tool_end(id: &str, is_error: bool, refused: bool) -> AgentEvent {
        AgentEvent::ToolEnd {
            id: id.to_string(),
            result: "{}".to_string(),
            is_error,
            elapsed_ms: 7,
            refused,
        }
    }

    #[test]
    fn todo_items_encode_the_handle_not_the_raw_id() {
        let items = vec![lofi_types::TodoItem {
            id: 1_786_294_694_788_353_138,
            title: "Wire API".to_string(),
            status: lofi_types::TodoStatus::InProgress,
            note: Some("bind.rs".to_string()),
        }];
        let encoded = encode(&AgentEvent::TodoUpdated { items }).unwrap();
        let item = &encoded["items"][0];
        assert_eq!(item["id"], "dkkkme3mpilu");
        assert_eq!(
            lofi_types::parse_short_id("dkkkme3mpilu"),
            Some(1_786_294_694_788_353_138),
            "the handle round-trips to the stored id"
        );
        assert_eq!(item["title"], "Wire API");
        assert_eq!(item["status"], "in_progress");
        assert_eq!(item["note"], "bind.rs");
    }

    fn assert_encodes(events: &[AgentEvent], expected: &[Value]) {
        assert_eq!(events.len(), expected.len());
        for (event, want) in events.iter().zip(expected) {
            assert_eq!(encode(event).as_ref(), Some(want), "{event:?}");
        }
    }

    #[test]
    fn text_tool_and_message_events_carry_their_fields() {
        assert_encodes(
            &[
                AgentEvent::Text("hi".to_string()),
                AgentEvent::Thinking("hmm".to_string()),
                tool_start("c1"),
                AgentEvent::ToolInput {
                    id: "c1".to_string(),
                    code: "return 1;".to_string(),
                    label: Some("one".to_string()),
                },
                tool_end("c1", false, false),
                AgentEvent::NativeToolStart {
                    parent: "c1".to_string(),
                    id: 3,
                    name: "read".to_string(),
                    args: "[]".to_string(),
                },
                AgentEvent::NativeToolEnd {
                    parent: "c1".to_string(),
                    id: 3,
                    result: "text".to_string(),
                    is_error: true,
                },
                AgentEvent::Error("fatal".to_string()),
                AgentEvent::Notice("heads up".to_string()),
            ],
            &[
                json!({ "type": "text", "text": "hi" }),
                json!({ "type": "thinking", "text": "hmm" }),
                json!({ "type": "tool_start", "id": "c1", "name": "exec" }),
                json!({ "type": "tool_input", "id": "c1", "code": "return 1;", "label": "one" }),
                json!({
                    "type": "tool_end",
                    "id": "c1",
                    "status": "ok",
                    "result": "{}",
                    "elapsed_ms": 7,
                }),
                json!({
                    "type": "native_tool_start",
                    "parent": "c1",
                    "id": 3,
                    "name": "read",
                    "args": "[]",
                }),
                json!({
                    "type": "native_tool_end",
                    "parent": "c1",
                    "id": 3,
                    "result": "text",
                    "is_error": true,
                }),
                json!({ "type": "error", "message": "fatal" }),
                json!({ "type": "notice", "message": "heads up" }),
            ],
        );
    }

    #[test]
    fn spend_retry_and_turn_events_carry_their_fields() {
        let usage_object = json!({
            "input_tokens": 10,
            "output_tokens": 4,
            "cache_read_tokens": 2,
            "cache_write_tokens": 1,
        });
        let model_object = json!({
            "provider": "p",
            "id": "m",
            "selected": "m",
            "thinking": model().thinking.as_str(),
            "service_tier": model().service_tier.as_str(),
        });
        assert_encodes(
            &[
                AgentEvent::RoundUsage {
                    cost: 0.5,
                    usage: usage(),
                },
                AgentEvent::TurnEnd {
                    model: model(),
                    elapsed_ms: 1234,
                    cost: 0.75,
                    usage: usage(),
                    stop_reason: Some(StopReason::EndTurn),
                    safety_stop: false,
                },
                AgentEvent::TurnFailed {
                    model: model(),
                    elapsed_ms: 12,
                    error: "boom".to_string(),
                    cost: 0.25,
                    usage: usage(),
                },
                AgentEvent::TurnCancelled {
                    model: model(),
                    elapsed_ms: 13,
                    cost: 0.125,
                    usage: usage(),
                },
                AgentEvent::RetryStart {
                    attempt: 1,
                    max_attempts: 3,
                    delay_ms: 100,
                    error: "transient".to_string(),
                },
            ],
            &[
                json!({ "type": "round", "usage": usage_object, "cost": 0.5 }),
                json!({
                    "type": "turn_end",
                    "model": model_object,
                    "usage": usage_object,
                    "cost": 0.75,
                    "stop_reason": "end_turn",
                    "duration_ms": 1234,
                }),
                json!({
                    "type": "turn_failed",
                    "model": model_object,
                    "error": "boom",
                    "cost": 0.25,
                    "duration_ms": 12,
                }),
                json!({
                    "type": "turn_cancelled",
                    "model": model_object,
                    "cost": 0.125,
                    "duration_ms": 13,
                }),
                json!({
                    "type": "retry",
                    "attempt": 1,
                    "max_attempts": 3,
                    "delay_ms": 100,
                    "error": "transient",
                }),
            ],
        );
    }

    #[test]
    fn events_a_caller_does_not_read_stay_out_of_the_stream() {
        assert_eq!(encode(&AgentEvent::RunStart), None);
        assert_eq!(
            encode(&AgentEvent::ToolInputDelta {
                id: "c1".to_string(),
                delta: "ret".to_string(),
            }),
            None
        );
    }

    #[test]
    fn a_call_the_policy_refused_ends_refused_even_when_it_failed() {
        // The script returned the blocked value, so the call itself is fine.
        let refused = encode(&tool_end("refused", false, true)).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");

        let failed_after_refusal = encode(&tool_end("both", true, true)).unwrap();
        assert_eq!(failed_after_refusal["status"], "refused");

        let clean = encode(&tool_end("clean", false, false)).unwrap();
        assert_eq!(clean["status"], "ok", "{clean}");

        let failed = encode(&tool_end("failed", true, false)).unwrap();
        assert_eq!(failed["status"], "error", "{failed}");
    }

    #[test]
    fn a_refusal_in_the_second_call_of_a_round_stays_with_that_call() {
        // Both starts stream ahead of either run, and nothing about the
        // order the events arrive in moves the flag to another call.
        let events = [
            tool_start("first"),
            tool_start("second"),
            tool_end("first", false, false),
            AgentEvent::ToolInput {
                id: "second".to_string(),
                code: "return 2;".to_string(),
                label: None,
            },
            tool_end("second", false, true),
        ];
        let ends: Vec<Value> = events
            .iter()
            .filter_map(encode)
            .filter(|value| value["type"] == "tool_end")
            .collect();

        assert_eq!(ends[0]["status"], "ok", "{}", ends[0]);
        assert_eq!(ends[1]["status"], "refused", "{}", ends[1]);
    }

    #[test]
    fn model_and_usage_match_the_summary_record_byte_for_byte() {
        let mut summary = PrintSummary::default();
        let events = [
            AgentEvent::RoundUsage {
                cost: 0.5,
                usage: usage(),
            },
            AgentEvent::TurnEnd {
                model: model(),
                elapsed_ms: 10,
                cost: 0.5,
                usage: usage(),
                stop_reason: Some(StopReason::EndTurn),
                safety_stop: false,
            },
        ];
        let mut encoded = Vec::new();
        for event in &events {
            summary.note(event);
            encoded.push(encode(event).unwrap());
        }
        let record = summary.record(10);

        let shape = |value: &Value| serde_json::to_string(value).unwrap();
        assert_eq!(shape(&encoded[0]["usage"]), shape(&record["usage"]));
        assert_eq!(shape(&encoded[1]["usage"]), shape(&record["usage"]));
        assert_eq!(shape(&encoded[1]["model"]), shape(&record["model"]));
        assert_eq!(
            shape(&encoded[1]["stop_reason"]),
            shape(&record["stop_reason"])
        );
    }
}
