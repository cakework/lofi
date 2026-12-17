//! The breakdown `lofi policy explain` prints for one command.

use lofi_types::{PolicyAction, SteerTool};

use super::engine::{Decision, ResolvedPolicy, Trace};
use super::extract::{is_command_assignment, SKIP_SEGMENT, STRIP_KEYWORDS};
use super::steer::{self, ToolSteer};
use super::token::{GroupKind, Token};

pub const STEER_TOOLS: [SteerTool; 2] = [SteerTool::Bash, SteerTool::Job];

#[derive(Debug)]
pub struct Explanation {
    pub command: String,
    /// The parsed command, one part per token.
    pub parts: Vec<Part>,
    pub trace: Trace,
    pub decision: Decision,
    /// Every ask becomes an allow.
    pub yolo: bool,
    pub tools: Vec<ToolReport>,
}

#[derive(Debug)]
pub struct ToolReport {
    pub tool: SteerTool,
    /// Empty when the decision is a deny: steering refuses only what would
    /// otherwise run or prompt.
    pub steer: ToolSteer,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The tool refuses and returns this message.
    Blocked(String),
    /// The tool asks the user to confirm, with this reason.
    Prompts(String),
    Runs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub text: String,
    pub kind: PartKind,
    /// How many groups enclose the part, for indentation.
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartKind {
    /// The program word.
    Program,
    Arg,
    /// A leading `NAME=value` word the shell applies to the command.
    Assignment,
    /// A shell keyword: stripped before the program, or a word of a segment
    /// the extractor ignores.
    Keyword,
    Operator,
    /// A redirect and its target.
    Redirect,
    Group(GroupKind),
}

#[must_use]
pub fn explain(policy: &ResolvedPolicy, command: &str) -> Explanation {
    let (decision, trace) = policy.evaluate_traced(command);
    let parts = parts(&trace.tokens);
    let tools = STEER_TOOLS
        .into_iter()
        .map(|tool| ToolReport {
            tool,
            steer: if decision.action == PolicyAction::Deny {
                ToolSteer::default()
            } else {
                steer::trace_for(&policy.steering, command, &policy.wrappers, tool)
            },
            outcome: outcome_for(policy, command, &decision, tool),
        })
        .collect();
    Explanation {
        command: command.to_string(),
        parts,
        trace,
        decision,
        yolo: policy.yolo,
        tools,
    }
}

fn outcome_for(
    policy: &ResolvedPolicy,
    command: &str,
    decision: &Decision,
    tool: SteerTool,
) -> Outcome {
    if decision.action != PolicyAction::Deny {
        if let Some(refusal) = policy.steering_for(command, tool) {
            return Outcome::Blocked(refusal.message);
        }
    }
    match decision.action {
        PolicyAction::Deny => Outcome::Blocked(decision.deny_message(tool, true)),
        PolicyAction::Ask => Outcome::Prompts(decision.reason.clone()),
        PolicyAction::Allow => Outcome::Runs,
    }
}

fn parts(tokens: &[Token]) -> Vec<Part> {
    let mut out = Vec::new();
    walk(tokens, 0, &mut out);
    out
}

/// Classify tokens the way the extractor splits them: a segment starts at an
/// operator, and its keywords and `NAME=value` words stay in front of the
/// program.
fn walk(tokens: &[Token], depth: usize, out: &mut Vec<Part>) {
    let mut started = false;
    let mut ignored = false;
    for token in tokens {
        let (text, kind) = match token {
            Token::Operator(op) => {
                started = false;
                ignored = false;
                (op.clone(), PartKind::Operator)
            }
            Token::Redirect { op, target } => (format!("{op} {target}"), PartKind::Redirect),
            Token::Group { tokens, kind } => {
                out.push(Part {
                    text: group_text(kind).to_string(),
                    kind: PartKind::Group(kind.clone()),
                    depth,
                });
                walk(tokens, depth + 1, out);
                started = true;
                continue;
            }
            Token::Word(word) => {
                let kind = if ignored {
                    PartKind::Keyword
                } else if started {
                    PartKind::Arg
                } else if SKIP_SEGMENT.contains(&word.as_str()) {
                    ignored = true;
                    PartKind::Keyword
                } else if is_command_assignment(word) {
                    PartKind::Assignment
                } else if STRIP_KEYWORDS.contains(&word.as_str()) {
                    PartKind::Keyword
                } else {
                    started = true;
                    PartKind::Program
                };
                (word.clone(), kind)
            }
        };
        out.push(Part { text, kind, depth });
    }
}

fn group_text(kind: &GroupKind) -> &'static str {
    match kind {
        GroupKind::Subshell => "(",
        GroupKind::Substitution => "$(",
        GroupKind::Backtick => "`",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::policy::defaults;
    use crate::policy::extract::CommandSource;
    use lofi_types::{CommandEntry, MatchMode, ShellPolicyConfig};

    fn default_policy() -> ResolvedPolicy {
        defaults::resolve(&ShellPolicyConfig::default())
    }

    fn allowing(match_str: &str, mode: MatchMode) -> ResolvedPolicy {
        defaults::resolve(&ShellPolicyConfig {
            allow: vec![CommandEntry {
                match_str: match_str.into(),
                mode,
            }],
            ..ShellPolicyConfig::default()
        })
    }

    #[test]
    fn parts_mark_the_program_arguments_and_operators() {
        let explanation = explain(&default_policy(), "FOO=1 git log | head");
        let parts: Vec<(&str, PartKind)> = explanation
            .parts
            .iter()
            .map(|part| (part.text.as_str(), part.kind.clone()))
            .collect();
        assert_eq!(
            parts,
            vec![
                ("FOO=1", PartKind::Assignment),
                ("git", PartKind::Program),
                ("log", PartKind::Arg),
                ("|", PartKind::Operator),
                ("head", PartKind::Program),
            ]
        );
    }

    #[test]
    fn a_group_lists_its_parts_at_a_deeper_level() {
        let explanation = explain(&default_policy(), "(git status)");
        assert_eq!(
            explanation.parts[0].kind,
            PartKind::Group(GroupKind::Subshell)
        );
        assert_eq!(explanation.parts[1].text, "git");
        assert_eq!(explanation.parts[1].kind, PartKind::Program);
        assert_eq!(explanation.parts[1].depth, 1);
    }

    #[test]
    fn a_redirect_shows_its_target_in_one_part() {
        let explanation = explain(&default_policy(), "git status > out.txt");
        let redirect = explanation
            .parts
            .iter()
            .find(|part| part.kind == PartKind::Redirect)
            .unwrap();
        assert_eq!(redirect.text, "> out.txt");
    }

    #[test]
    fn commands_carry_the_rule_that_matched() {
        let policy = allowing("git", MatchMode::Prefix);
        let explanation = explain(&policy, "git status; ls");
        let commands = &explanation.trace.commands;
        assert_eq!(commands[0].text, "git status");
        assert_eq!(commands[0].allow.as_ref().unwrap().match_str, "git");
        assert!(commands[1].allow.is_none(), "{:?}", commands[1]);
    }

    #[test]
    fn a_wrapper_exposes_its_inner_command() {
        let explanation = explain(&default_policy(), "sh -c 'git status'");
        let commands = &explanation.trace.commands;
        assert_eq!(commands[0].source, CommandSource::Direct);
        assert_eq!(commands[1].source, CommandSource::WrapperArg);
        assert_eq!(commands[1].text, "git status");
    }

    #[test]
    fn steer_reports_the_message_for_each_tool() {
        let explanation = explain(&default_policy(), "sleep 5");
        let bash = &explanation.tools[0];
        let job = &explanation.tools[1];
        assert_eq!(bash.tool, SteerTool::Bash);
        assert_eq!(job.tool, SteerTool::Job);
        let message = bash.steer.message.as_deref().unwrap();
        assert!(message.contains("foreground sleep"), "{message}");
        assert!(message.contains("Set steer: false"), "{message}");
        assert!(job.steer.message.is_none());
        assert_eq!(job.steer.skipped.len(), 1);
    }

    #[test]
    fn a_redirect_rule_covers_a_job_alone() {
        let explanation = explain(&default_policy(), "echo hi > out.txt");
        assert!(explanation.tools[0].steer.message.is_none());
        assert!(explanation.tools[1].steer.message.is_some());
    }

    #[test]
    fn the_outcome_is_what_the_tool_returns() {
        // The bash call steers; the job has no sleep rule and asks.
        let sleep = explain(&default_policy(), "sleep 5");
        let Outcome::Blocked(message) = &sleep.tools[0].outcome else {
            panic!("{:?}", sleep.tools[0].outcome);
        };
        assert!(message.contains("foreground sleep"), "{message}");
        assert_eq!(
            sleep.tools[1].outcome,
            Outcome::Prompts("no policy match: sleep".into())
        );

        let asked = explain(&default_policy(), "ls");
        assert_eq!(
            asked.tools[0].outcome,
            Outcome::Prompts("no policy match: ls".into())
        );

        let allowed = explain(&allowing("git", MatchMode::Prefix), "git status");
        assert_eq!(allowed.tools[0].outcome, Outcome::Runs);
        assert_eq!(allowed.tools[1].outcome, Outcome::Runs);
    }

    #[test]
    fn a_deny_outcome_drops_the_job_spawn_suggestion_for_a_job() {
        let explanation = explain(&default_policy(), "sudo rm -rf /");
        assert_eq!(explanation.decision.action, PolicyAction::Deny);
        assert!(explanation.tools[0].steer.message.is_none());
        assert_eq!(
            explanation.tools[0].outcome,
            Outcome::Blocked(
                "blocked by shell policy: denied: sudo (command: sudo rm -rf /)".into()
            )
        );

        // A deny tells bash to use jobSpawn, and drops that for jobSpawn itself.
        let background = explain(&default_policy(), "echo hi &");
        let Outcome::Blocked(bash) = &background.tools[0].outcome else {
            panic!("{:?}", background.tools[0].outcome);
        };
        assert!(bash.contains("use lofi.jobSpawn"), "{bash}");
        let Outcome::Blocked(job) = &background.tools[1].outcome else {
            panic!("{:?}", background.tools[1].outcome);
        };
        assert!(!job.contains("use lofi.jobSpawn"), "{job}");
    }

    #[test]
    fn a_parse_error_leaves_no_parts() {
        let explanation = explain(&default_policy(), "git \"unterminated");
        assert_eq!(explanation.parts.len(), 0);
        assert_eq!(
            explanation.trace.parse_error.as_deref(),
            Some("Unmatched double quote")
        );
    }
}
