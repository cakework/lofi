//! Steering: refuse a command and name a better tool instead. `steer: false`
//! on the call opts out.
//!
//! `[[steer]]` entries and the shipped rules form one ordered list; the first
//! match wins. `lofi.sleep` steers on live work instead of on a command, so
//! the two surfaces share only the refusal shape.

use std::cell::OnceCell;

use lofi_types::{MatchMode, SteerEntry, SteerTool};

use super::engine::{match_entry, prefix_match, steering_commands};
use super::extract::{effective_argv, ExtractedCommand, WrapperRuleMap};
use super::token::{tokenize, Token};

pub const STEER_OPT_OUT: &str = "Set steer: false to run this command.";

pub const SLEEP_OPT_OUT: &str = "Call lofi.sleep(seconds, { steer: false }) to wait anyway.";

#[must_use]
pub fn refusal(hint: &str, opt_out: &str) -> String {
    format!("Steering: {hint}\n{opt_out}")
}

#[derive(Debug, Clone)]
pub struct SteerRule {
    match_str: String,
    mode: MatchMode,
    hint: String,
    /// The tools the rule refuses for; empty covers every tool.
    tools: Vec<SteerTool>,
}

impl SteerRule {
    /// `None` when the entry has no `mode`, no `hint`, or no `match` outside
    /// `redirect`.
    pub(crate) fn from_entry(entry: &SteerEntry) -> Option<Self> {
        let mode = entry.mode?;
        if entry.hint.trim().is_empty() {
            return None;
        }
        if entry.match_str.trim().is_empty() && mode != MatchMode::Redirect {
            return None;
        }
        Some(Self {
            match_str: entry.match_str.trim().to_string(),
            mode,
            hint: entry.hint.trim_end().to_string(),
            tools: entry.tools.clone(),
        })
    }

    fn covers(&self, tool: SteerTool) -> bool {
        self.tools.is_empty() || self.tools.contains(&tool)
    }

    /// The name `lofi policy explain` reports: the `match`, or the `mode` when
    /// the rule has no `match`.
    #[must_use]
    pub fn name(&self) -> &str {
        if self.match_str.is_empty() {
            mode_name(self.mode)
        } else {
            &self.match_str
        }
    }

    fn matches(&self, input: &SteerInput<'_>) -> bool {
        match self.mode {
            MatchMode::Whole => whole_argv(input.tokens, input.wrappers)
                .is_some_and(|argv| prefix_match(&argv.join(" "), &self.match_str)),
            MatchMode::Pipe => pipe_tail(input.tokens, input.wrappers)
                .is_some_and(|stage| prefix_match(&stage, &self.match_str)),
            MatchMode::Redirect => trailing_writes(input.tokens)
                .into_iter()
                .any(|target| !is_consumed(input.tokens, target)),
            mode => input
                .commands()
                .iter()
                .any(|cmd| match_entry(cmd, &self.match_str, mode)),
        }
    }
}

/// The rule a `[[steer]]` entry names, or `None` when it names neither.
#[must_use]
pub fn entry_key(entry: &SteerEntry) -> Option<String> {
    let match_str = entry.match_str.trim();
    if !match_str.is_empty() {
        return Some(match_str.to_string());
    }
    entry.mode.map(|mode| mode_name(mode).to_string())
}

/// The `mode` spelling of a variant, as `policy.toml` and error messages write
/// it.
#[must_use]
pub fn mode_name(mode: MatchMode) -> &'static str {
    match mode {
        MatchMode::Exact => "exact",
        MatchMode::Prefix => "prefix",
        MatchMode::Substring => "substring",
        MatchMode::Args => "args",
        MatchMode::Whole => "whole",
        MatchMode::Pipe => "pipe",
        MatchMode::Redirect => "redirect",
    }
}

/// What a rule decides against. Extraction is lazy: the token modes never need
/// it.
struct SteerInput<'a> {
    tokens: &'a [Token],
    wrappers: &'a WrapperRuleMap,
    commands: OnceCell<Vec<ExtractedCommand>>,
}

impl<'a> SteerInput<'a> {
    fn new(tokens: &'a [Token], wrappers: &'a WrapperRuleMap) -> Self {
        Self {
            tokens,
            wrappers,
            commands: OnceCell::new(),
        }
    }

    fn commands(&self) -> &[ExtractedCommand] {
        self.commands
            .get_or_init(|| steering_commands(self.tokens, self.wrappers))
    }
}

/// What steering says about one command for one tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSteer {
    /// The first rule that covers the tool and matches.
    pub rule: Option<(String, MatchMode)>,
    /// The message that rule returns.
    pub message: Option<String>,
    /// Rules that match but do not cover this tool: a tool difference must not
    /// hide why a rule did not fire.
    pub skipped: Vec<(String, MatchMode)>,
}

/// The steering answer for `cmd` under `tool`.
#[must_use]
pub fn trace_for(
    rules: &[SteerRule],
    cmd: &str,
    wrappers: &WrapperRuleMap,
    tool: SteerTool,
) -> ToolSteer {
    let Ok(tokens) = tokenize(cmd) else {
        return ToolSteer::default();
    };
    let input = SteerInput::new(&tokens, wrappers);
    let mut trace = ToolSteer::default();
    for rule in rules {
        if !rule.matches(&input) {
            continue;
        }
        let entry = (rule.name().to_string(), rule.mode);
        if rule.covers(tool) {
            trace.rule = Some(entry);
            trace.message = Some(refusal(&rule.hint, STEER_OPT_OUT));
            break;
        }
        trace.skipped.push(entry);
    }
    trace
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteeringRefusal {
    pub rule: String,
    pub message: String,
}

/// The first rule in list order that covers `tool` and matches decides.
#[must_use]
pub fn refusal_for(
    rules: &[SteerRule],
    cmd: &str,
    wrappers: &WrapperRuleMap,
    tool: SteerTool,
) -> Option<SteeringRefusal> {
    let trace = trace_for(rules, cmd, wrappers, tool);
    Some(SteeringRefusal {
        rule: trace.rule?.0,
        message: trace.message?,
    })
}

/// The rules the tool ships, as `[[steer]]` entries. A file entry with the
/// same `match` replaces one, or turns it off with `enabled = false`.
#[must_use]
pub fn builtin_entries() -> Vec<SteerEntry> {
    let rule = |match_str: &str, mode: MatchMode, hint: &str, tools: &[SteerTool]| SteerEntry {
        match_str: match_str.to_string(),
        mode: Some(mode),
        hint: hint.to_string(),
        tools: tools.to_vec(),
        enabled: true,
    };
    vec![
        // Bash only: a job outlives the turn.
        rule("sleep", MatchMode::Whole, SLEEP_HINT, &[SteerTool::Bash]),
        rule(
            "claude",
            MatchMode::Prefix,
            CLAUDE_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        rule(
            "codex",
            MatchMode::Prefix,
            CODEX_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        rule(
            "head",
            MatchMode::Pipe,
            PIPE_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        rule(
            "tail",
            MatchMode::Pipe,
            PIPE_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        rule(
            "grep",
            MatchMode::Pipe,
            PIPE_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        rule(
            "sed -n",
            MatchMode::Pipe,
            PIPE_HINT,
            &[SteerTool::Bash, SteerTool::Job],
        ),
        // Job only: a foreground command reads the file itself.
        rule("", MatchMode::Redirect, REDIRECT_HINT, &[SteerTool::Job]),
    ]
}

#[must_use]
pub fn builtin_rules() -> Vec<SteerRule> {
    builtin_entries()
        .iter()
        .filter_map(SteerRule::from_entry)
        .collect()
}

const SLEEP_HINT: &str = "this command is a foreground sleep. For a short wait use lofi.sleep(5). End the turn when the wait is long and let the notification wake you (for example lofi.notifyAt(\"2026-01-01T09:00:00+00:00\", \"msg\"), or lofi.notifyEvery(\"5m\", \"tick\") for a repeating wake-up).";

const CLAUDE_HINT: &str =
    "this command runs the claude CLI. Use lofi.subagent({ prompt: \"review this\" }) instead.";

const CODEX_HINT: &str =
    "this command runs the codex CLI. Use lofi.subagent({ prompt: \"review this\" }) instead.";

const PIPE_HINT: &str = "this command ends in an output filter. Output is already capped, and the pipe makes `code` the filter's status. Run the command unpiped and filter `output` in the script.";

const REDIRECT_HINT: &str = "this job redirects its output to a file. Use lofi.jobRead instead.";

/// The argv when the whole line is one command; `None` for anything else on
/// the line.
fn whole_argv(tokens: &[Token], wrappers: &WrapperRuleMap) -> Option<Vec<String>> {
    Some(effective_argv(&plain_words(tokens)?, wrappers))
}

/// The words of the pipeline's last stage; `None` without a pipeline.
fn pipe_tail(tokens: &[Token], wrappers: &WrapperRuleMap) -> Option<String> {
    let pipe = tokens
        .iter()
        .rposition(|token| matches!(token, Token::Operator(op) if op == "|"))?;
    let words: Vec<&str> = tokens[pipe + 1..]
        .iter()
        .map_while(|token| match token {
            Token::Word(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();
    let argv = effective_argv(&words, wrappers);
    (!argv.is_empty()).then(|| argv.join(" "))
}

/// The files the last segment writes by redirect, `/dev/` targets left out.
/// Only the last segment: `echo $$ > pid; exec sleep 60` writes a file nothing
/// reads.
fn trailing_writes(tokens: &[Token]) -> Vec<&str> {
    let start = tokens
        .iter()
        .rposition(|token| matches!(token, Token::Operator(op) if ends_command(op)))
        .map_or(0, |index| index + 1);
    tokens[start..]
        .iter()
        .filter_map(|token| match token {
            Token::Redirect { op, target } if op.ends_with('>') && !target.starts_with("/dev/") => {
                Some(target.as_str())
            }
            _ => None,
        })
        .collect()
}

/// Whether anything else in the command names `target`, groups included.
fn is_consumed(tokens: &[Token], target: &str) -> bool {
    tokens.iter().any(|token| match token {
        Token::Word(word) => word == target,
        Token::Redirect { op, target: read } => {
            op.ends_with('<') && !op.ends_with("<<") && read == target
        }
        Token::Group { tokens, .. } => is_consumed(tokens, target),
        Token::Operator(_) => false,
    })
}

fn ends_command(op: &str) -> bool {
    matches!(op, ";" | "&&" | "||" | "&")
}

fn plain_words(tokens: &[Token]) -> Option<Vec<&str>> {
    tokens
        .iter()
        .map(|t| match t {
            Token::Word(w) => Some(w.as_str()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use lofi_types::ShellPolicyConfig;

    fn wrappers() -> WrapperRuleMap {
        crate::policy::defaults::resolve(&ShellPolicyConfig::default()).wrappers
    }

    fn refusal(cmd: &str) -> Option<String> {
        refusal_for(&builtin_rules(), cmd, &wrappers(), SteerTool::Bash).map(|r| r.message)
    }

    fn job_refusal(cmd: &str) -> Option<String> {
        refusal_for(&builtin_rules(), cmd, &wrappers(), SteerTool::Job).map(|r| r.message)
    }

    fn entry(match_str: &str, hint: &str) -> SteerEntry {
        SteerEntry {
            match_str: match_str.into(),
            mode: Some(MatchMode::Prefix),
            hint: hint.into(),
            tools: Vec::new(),
            enabled: true,
        }
    }

    fn configured(match_str: &str, hint: &str) -> SteerRule {
        SteerRule::from_entry(&entry(match_str, hint)).unwrap()
    }

    #[test]
    fn plain_sleep_gets_the_sleep_refusal() {
        for cmd in ["sleep 30", "sleep 5", "sleep 0.5", "sleep .5", "sleep 30s"] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("End the turn"), "{cmd}: {r}");
            assert!(r.contains("lofi.sleep"), "{cmd}: {r}");
            assert!(r.contains("notifyAt"), "{cmd}: {r}");
            assert!(r.contains("notifyEvery"), "{cmd}: {r}");
        }
    }

    #[test]
    fn sleep_refusal_names_the_opt_out() {
        let r = refusal("sleep 30").unwrap();
        let lines: Vec<_> = r.lines().collect();
        assert_eq!(lines.len(), 2, "{r}");
        assert!(lines[1].contains("steer: false"), "{r}");
    }

    #[test]
    fn compound_commands_get_no_sleep_refusal() {
        for cmd in [
            "sleep 5 && make",
            "echo hi > /tmp/x; sleep 1",
            "sleep 5 | cat",
            "sleep 5 &",
            "sh -c 'sleep 5'",
            "sleep 1 && sleep 2",
        ] {
            assert!(refusal(cmd).is_none(), "{cmd}");
        }
    }

    #[test]
    fn a_sleep_call_with_an_env_assignment_still_matches() {
        let r = refusal("FOO=1 sleep 5").unwrap();
        assert!(r.contains("End the turn"), "{r}");
    }

    #[test]
    fn a_sleep_call_with_any_arguments_is_the_whole_line() {
        // The arguments are not the rule's business.
        for cmd in ["sleep", "sleep --help", "sleep $SECONDS"] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("lofi.sleep"), "{cmd}: {r}");
        }
    }

    #[test]
    fn external_agent_clis_get_the_subagent_refusal() {
        for cmd in ["claude -p 'review this'", "FOO=1 codex exec hello", "codex"] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("lofi.subagent"), "{cmd}: {r}");
        }
    }

    #[test]
    fn cli_refusal_names_the_opt_out() {
        let r = refusal("claude -p 'review this'").unwrap();
        let lines: Vec<_> = r.lines().collect();
        assert_eq!(lines.len(), 2, "{r}");
        assert!(lines[1].contains("steer: false"), "{r}");
    }

    #[test]
    fn paths_arguments_and_search_patterns_get_no_cli_refusal() {
        for cmd in [
            "grep -rn codex .",
            "cat tmp/codex-notes",
            "/usr/bin/claude -p x",
            "./claude -p x",
            "echo claude",
            "claude-tools --version",
        ] {
            assert!(refusal(cmd).is_none(), "{cmd}");
        }
    }

    #[test]
    fn sleep_with_an_option_terminator_still_matches() {
        for cmd in ["sleep -- 5", "sleep -- 5s", "sleep 1 -- 2"] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("End the turn"), "{cmd}: {r}");
        }
    }

    #[test]
    fn argv_wrapped_clis_get_the_subagent_refusal() {
        for cmd in [
            "env claude -p 'review this'",
            "FOO=1 env codex exec hello",
            "env -- claude",
            "command claude -p x",
        ] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("lofi.subagent"), "{cmd}: {r}");
        }
    }

    #[test]
    fn argv_wrapped_sleep_gets_the_sleep_refusal() {
        for cmd in ["env sleep 5", "sudo sleep 5", "nice sleep 5"] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("End the turn"), "{cmd}: {r}");
        }
    }

    #[test]
    fn wrapper_options_and_assignments_still_reveal_the_inner_command() {
        for cmd in [
            "env -u FOO sleep 5",
            "nice FOO=1 sleep 5",
            "nice -n 5 sleep 5",
            "sudo -u root sleep 5",
            "env FOO=1 sleep 5",
        ] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("End the turn"), "{cmd}: {r}");
        }
        let r = refusal("sudo FOO=1 claude").unwrap();
        assert!(r.contains("lofi.subagent"), "{r}");
    }

    #[test]
    fn a_shell_program_is_not_an_argv() {
        // A shell program is one quoted word, not an argv.
        assert!(refusal("sh -c 'sleep 5'").is_none());
        assert!(refusal("docker run img sleep 5").is_none());
    }

    #[test]
    fn a_cli_call_inside_a_wrapper_is_still_refused() {
        // Prefix matches extracted commands, including behind a wrapper.
        for cmd in [
            "sh -c 'claude -p x'",
            "bash -c 'codex exec hi'",
            "podman run img claude -p x",
        ] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("lofi.subagent"), "{cmd}: {r}");
        }
    }

    #[test]
    fn a_pipeline_ending_in_an_output_filter_is_refused() {
        for cmd in [
            "cargo test 2>&1 | tail -20",
            "rg foo | head -3",
            "jj log | grep fix",
            "lofi docs | sed -n 1,10p",
            "cat x | env tail -1",
            "git log | grep fix && echo done",
        ] {
            let r = refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("Output is already capped"), "{cmd}: {r}");
        }
    }

    #[test]
    fn a_job_redirect_nothing_reads_is_refused() {
        for cmd in [
            "cargo build > build.log 2>&1",
            "lofi docs >> d.txt",
            "cd x && cargo test 2> err.txt",
        ] {
            let r = job_refusal(cmd).unwrap_or_else(|| panic!("{cmd}: expected refusal"));
            assert!(r.contains("lofi.jobRead"), "{cmd}: {r}");
            assert!(
                r.lines().last().unwrap().contains("steer: false"),
                "{cmd}: {r}"
            );
        }
    }

    #[test]
    fn a_job_redirect_the_command_reads_is_allowed() {
        for cmd in [
            "cargo build > build.log 2>&1; tail -5 build.log",
            "cargo test > out.log; cat out.log",
            "printf x > out.log; cat < out.log",
            "cat f > f",
            "cargo test 2>/dev/null",
            "echo $$ > pid; exec sleep 60",
            "printf done",
        ] {
            assert!(job_refusal(cmd).is_none(), "{cmd}");
        }
    }

    #[test]
    fn a_job_sleep_is_left_to_the_caller() {
        // A job outlives the turn, so the `lofi.sleep` hint would be wrong.
        for cmd in ["sleep 30", "env sleep 5", "FOO=1 sleep 1"] {
            assert!(job_refusal(cmd).is_none(), "{cmd}");
            assert!(refusal(cmd).is_some(), "{cmd}");
        }
    }

    #[test]
    fn a_job_keeps_the_refusals_that_apply_to_it() {
        for cmd in ["claude -p x", "cargo test | tail -5"] {
            assert!(job_refusal(cmd).is_some(), "{cmd}");
        }
    }

    #[test]
    fn a_foreground_redirect_is_left_alone() {
        // A foreground command reads the file itself.
        for cmd in ["cargo build > build.log 2>&1", "lofi docs >> d.txt"] {
            assert!(refusal(cmd).is_none(), "{cmd}");
            assert!(job_refusal(cmd).is_some(), "{cmd}");
        }
    }

    #[test]
    fn a_configured_rule_wins_over_the_builtin_after_it() {
        let mut rules = vec![configured("sleep", "Configured sleep hint.")];
        rules.extend(builtin_rules());
        let refused = refusal_for(&rules, "sleep 30", &wrappers(), SteerTool::Bash).unwrap();
        assert_eq!(refused.rule, "sleep");
        assert!(
            refused.message.contains("Configured sleep hint."),
            "{}",
            refused.message
        );
    }

    #[test]
    fn every_rule_labels_itself_for_explain() {
        let rules = builtin_rules();
        for (cmd, label) in [
            ("sleep 30", "sleep"),
            ("claude -p hi", "claude"),
            ("rg foo | head -3", "head"),
            ("cargo test | sed -n 1,10p", "sed -n"),
        ] {
            let refused = refusal_for(&rules, cmd, &wrappers(), SteerTool::Bash).unwrap();
            assert_eq!(refused.rule, label, "{cmd}");
        }
        assert_eq!(configured("git", "Use jj.").name(), "git");
        let redirect = SteerRule::from_entry(
            builtin_entries()
                .iter()
                .find(|entry| entry.mode == Some(MatchMode::Redirect))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(redirect.name(), "redirect");
    }

    #[test]
    fn a_configured_rule_names_only_the_tools_it_lists() {
        let mut rule = entry("git", "Use jj.");
        rule.tools = vec![SteerTool::Bash];
        let bash_only = SteerRule::from_entry(&rule).unwrap();
        assert!(bash_only.covers(SteerTool::Bash));
        assert!(!bash_only.covers(SteerTool::Job));
        rule.tools = Vec::new();
        let both = SteerRule::from_entry(&rule).unwrap();
        assert!(both.covers(SteerTool::Job));
    }

    #[test]
    fn the_pipe_refusal_names_the_opt_out() {
        let r = refusal("cargo test | tail -20").unwrap();
        let lines: Vec<_> = r.lines().collect();
        assert_eq!(lines.len(), 2, "{r}");
        assert!(lines[1].contains("steer: false"), "{r}");
    }

    #[test]
    fn a_pipeline_that_ends_in_anything_else_is_left_alone() {
        for cmd in [
            "printf 'a\\n' | cat",
            "ls | sort",
            "cat f | wc -l",
            "printf 'a\\n' | sed s/a/b/",
            "env tail --version",
            "grep foo file",
        ] {
            assert!(refusal(cmd).is_none(), "{cmd}");
        }
    }

    #[test]
    fn a_filter_that_is_not_the_last_stage_is_left_alone() {
        for cmd in ["cat x | grep a | wc -l", "sh -c 'a | tail -1'"] {
            assert!(refusal(cmd).is_none(), "{cmd}");
        }
    }
}
