//! The text UI of `lofi policy explain`: the command, the tokens, the policy
//! evaluation, and what each tool does with it.

use std::io::{IsTerminal, Write};

use anyhow::Context;
use lofi_code::policy::engine::{
    CommandTrace, HeredocTrace, RedirectTrace, RedirectVerdict, RuleRef, Trace,
};
use lofi_code::policy::explain::{Explanation, Outcome, Part, PartKind, ToolReport};
use lofi_code::policy::extract::CommandSource;
use lofi_code::policy::token::GroupKind;
use lofi_types::{PolicyAction, SteerTool};
use unicode_width::UnicodeWidthStr;

/// The widest line laid out, whatever the terminal size.
const MAX_WIDTH: usize = 100;

/// Every meaning a color carries also has a glyph and a word.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ink {
    Plain,
    Bold,
    Dim,
    Allow,
    Ask,
    Deny,
}

/// ANSI styling. Off when stdout is not a terminal or `NO_COLOR` is set.
struct Paint {
    on: bool,
}

impl Paint {
    fn for_stdout() -> Self {
        Self {
            on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn style(&self, code: &str, text: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn ink(&self, ink: Ink, text: &str) -> String {
        match ink {
            Ink::Plain => text.to_string(),
            Ink::Bold => self.style("1", text),
            Ink::Dim => self.style("2", text),
            Ink::Allow => self.style("32", text),
            Ink::Ask => self.style("33", text),
            Ink::Deny => self.style("31", text),
        }
    }
}

struct Span {
    ink: Ink,
    text: String,
}

impl Span {
    fn new(ink: Ink, text: impl Into<String>) -> Self {
        Self {
            ink,
            text: text.into(),
        }
    }
}

type Line = Vec<Span>;

pub fn print(command: &str) -> anyhow::Result<()> {
    let explanation =
        lofi_core::config_loader::explain_shell_policy(command).context("evaluate shell policy")?;
    let paint = Paint::for_stdout();
    let lines = build(&explanation, terminal_width());
    let stdout = std::io::stdout();
    render(&lines, &paint, &mut stdout.lock()).context("write the explanation")
}

/// `None` when stdout is not a terminal: the text must not be rewrapped.
fn terminal_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    let (cols, _) = crossterm::terminal::size().ok()?;
    Some(usize::from(cols).clamp(40, MAX_WIDTH))
}

fn build(explanation: &Explanation, width: Option<usize>) -> Vec<Line> {
    let mut lines = Vec::new();
    push_command(&mut lines, &explanation.command);
    if !explanation.parts.is_empty() {
        lines.push(Vec::new());
        lines.push(vec![Span::new(Ink::Bold, "Tokens:")]);
        for (index, part) in explanation.parts.iter().enumerate() {
            lines.push(part_line(index + 1, part));
        }
    }
    let reading = reading_lines(explanation);
    if !reading.is_empty() {
        lines.push(Vec::new());
        lines.push(vec![Span::new(Ink::Bold, "Policy evaluation:")]);
        lines.extend(reading);
    }
    for report in &explanation.tools {
        lines.push(Vec::new());
        push_card(&mut lines, &card_for(explanation, report), width);
    }
    lines
}

fn render(lines: &[Line], paint: &Paint, out: &mut impl Write) -> std::io::Result<()> {
    for line in lines {
        for span in line {
            write!(out, "{}", paint.ink(span.ink, &span.text))?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn push_command(lines: &mut Vec<Line>, command: &str) {
    let mut parts = command.split('\n');
    let first = parts.next().unwrap_or_default();
    lines.push(vec![Span::new(Ink::Dim, "$ "), Span::new(Ink::Bold, first)]);
    for rest in parts {
        lines.push(vec![Span::new(Ink::Bold, format!("  {rest}"))]);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Allow,
    Ask,
    Deny,
    Steer,
}

struct Card {
    tool: SteerTool,
    verdict: Verdict,
    /// Whether the steering refusal is the caller's to opt out of.
    overridable: bool,
    body: Vec<String>,
}

fn card_for(explanation: &Explanation, report: &ToolReport) -> Card {
    match &report.outcome {
        Outcome::Runs => Card {
            tool: report.tool,
            verdict: Verdict::Allow,
            overridable: false,
            body: runs_note(explanation, report).into_iter().collect(),
        },
        Outcome::Prompts(_) => Card {
            tool: report.tool,
            verdict: Verdict::Ask,
            overridable: false,
            body: ask_reason(explanation)
                .as_deref()
                .map_or_default(text_lines),
        },
        Outcome::Blocked(message) => {
            let steered = report.steer.message.as_deref() == Some(message.as_str());
            Card {
                tool: report.tool,
                verdict: if steered {
                    Verdict::Steer
                } else {
                    Verdict::Deny
                },
                overridable: steered && explanation.decision.action != PolicyAction::Deny,
                body: text_lines(message),
            }
        }
    }
}

fn text_lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// The note on a surprising run: a rule that covers another tool, or `yolo`.
fn runs_note(explanation: &Explanation, report: &ToolReport) -> Option<String> {
    if let Some((name, mode)) = report.steer.skipped.first() {
        let covered: Vec<&str> = explanation
            .tools
            .iter()
            .filter(|other| other.tool != report.tool)
            .filter(|other| {
                other
                    .steer
                    .rule
                    .as_ref()
                    .is_some_and(|rule| rule.0 == *name && rule.1 == *mode)
            })
            .map(|other| tool_name(other.tool))
            .collect();
        let value = if covered.is_empty() {
            format!("steering rule `{name}` covers another tool")
        } else {
            format!("steering rule `{name}` covers {} only", list_and(&covered))
        };
        return Some(value);
    }
    if explanation.yolo
        && explanation.decision.action == PolicyAction::Allow
        && would_ask(explanation)
    {
        let reason = &explanation.decision.reason;
        let value = if reason.is_empty() {
            "yolo turns the ask into an allow".to_string()
        } else {
            format!("yolo turns the ask into an allow ({reason})")
        };
        return Some(value);
    }
    None
}

fn would_ask(explanation: &Explanation) -> bool {
    let trace = &explanation.trace;
    trace.commands.iter().any(|command| command.ask.is_some())
        || trace
            .redirects
            .iter()
            .any(|redirect| redirect.verdict == RedirectVerdict::Refused(PolicyAction::Ask))
        || trace
            .heredocs
            .iter()
            .any(|heredoc| heredoc.action == PolicyAction::Ask)
        || trace
            .commands
            .iter()
            .any(|command| command.allow.is_none() && command.deny.is_none() && !command.wrapper)
}

fn ask_reason(explanation: &Explanation) -> Option<String> {
    let trace = &explanation.trace;
    if let Some(error) = &trace.parse_error {
        return Some(format!("parse error ({error})"));
    }
    if trace.commands.is_empty() {
        return Some("empty command".to_string());
    }
    if let Some(rule) = trace
        .commands
        .iter()
        .find_map(|command| command.ask.as_ref())
    {
        return Some(format!("ask rule {}", rule_text(rule)));
    }
    if let Some(redirect) = trace
        .redirects
        .iter()
        .find(|redirect| redirect.verdict == RedirectVerdict::Refused(PolicyAction::Ask))
    {
        return Some(format!(
            "redirect policy (`{} {}`)",
            redirect.op, redirect.target
        ));
    }
    if let Some(heredoc) = trace
        .heredocs
        .iter()
        .find(|heredoc| heredoc.action == PolicyAction::Ask)
    {
        return Some(format!(
            "heredoc policy (`{} {}`)",
            heredoc.op, heredoc.target
        ));
    }
    if let Some(command) = trace
        .commands
        .iter()
        .find(|command| command.allow.is_none() && !command.wrapper)
    {
        return Some(format!("no rule matches `{}`", command.text));
    }
    let reason = &explanation.decision.reason;
    if reason.is_empty() {
        return None;
    }
    Some(reason.clone())
}

fn push_card(lines: &mut Vec<Line>, card: &Card, width: Option<usize>) {
    let (mark, verdict) = match card.verdict {
        Verdict::Allow => (Mark::Allow, "allow"),
        Verdict::Ask => (Mark::Ask, "ask"),
        Verdict::Deny => (Mark::Deny, "deny"),
        Verdict::Steer => (Mark::Deny, "steer"),
    };
    let ink = mark.ink();
    let mut headline = vec![
        Span::new(Ink::Bold, tool_name(card.tool)),
        Span::new(Ink::Plain, ": "),
        Span::new(ink, mark.glyph()),
        Span::new(Ink::Plain, " "),
        Span::new(ink, verdict),
    ];
    if card.overridable {
        headline.push(Span::new(Ink::Plain, " (overridable)"));
    }
    lines.push(headline);
    for part in &card.body {
        for line in wrap(part, available(width, 2)) {
            lines.push(vec![
                Span::new(Ink::Plain, "▌ "),
                Span::new(Ink::Plain, line),
            ]);
        }
    }
}

fn tool_name(tool: SteerTool) -> &'static str {
    match tool {
        SteerTool::Bash => "lofi.bash",
        SteerTool::Job => "lofi.jobSpawn",
    }
}

/// Join names the way a sentence does: `a`, `a and b`, `a, b, and c`.
fn list_and(names: &[&str]) -> String {
    let Some((last, rest)) = names.split_last() else {
        return String::new();
    };
    match rest {
        [] => (*last).to_string(),
        [first] => format!("{first} and {last}"),
        _ => format!("{}, and {last}", rest.join(", ")),
    }
}

fn rule_text(rule: &RuleRef) -> String {
    format!(
        "`{}` ({})",
        rule.match_str,
        lofi_code::policy::steer::mode_name(rule.mode)
    )
}

/// The width left after `prefix` columns, or `usize::MAX` when the text is not
/// rewrapped.
fn available(width: Option<usize>, prefix: usize) -> usize {
    width.map_or(usize::MAX, |width| width.saturating_sub(prefix))
}

/// Greedy wrap at spaces; a newline starts a new line and a long word stays
/// whole.
fn wrap(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        if limit == usize::MAX {
            out.push(paragraph.to_string());
            continue;
        }
        let mut line = String::new();
        let mut used = 0usize;
        for word in paragraph.split_whitespace() {
            let width = word.width();
            if line.is_empty() {
                line.push_str(word);
                used = width;
            } else if used + 1 + width <= limit {
                line.push(' ');
                line.push_str(word);
                used += 1 + width;
            } else {
                out.push(std::mem::take(&mut line));
                line.push_str(word);
                used = width;
            }
        }
        out.push(line);
    }
    out
}

#[derive(Clone, Copy)]
enum Mark {
    Allow,
    Ask,
    Deny,
    Neutral,
}

impl Mark {
    fn glyph(self) -> &'static str {
        match self {
            Mark::Allow => "✓",
            Mark::Ask => "?",
            Mark::Deny => "✗",
            Mark::Neutral => "-",
        }
    }

    fn ink(self) -> Ink {
        match self {
            Mark::Allow => Ink::Allow,
            Mark::Ask => Ink::Ask,
            Mark::Deny => Ink::Deny,
            Mark::Neutral => Ink::Dim,
        }
    }
}

/// One line per extracted command, with its redirects and heredocs under it.
fn reading_lines(explanation: &Explanation) -> Vec<Line> {
    let trace = &explanation.trace;
    if trace.commands.is_empty() || !any_rule_decided(trace) {
        return Vec::new();
    }
    let redirects = owned_redirects(trace);
    let heredocs = owned_heredocs(trace);
    let mut lines = Vec::new();
    for (index, command) in trace.commands.iter().enumerate() {
        lines.push(reading_line(
            0,
            command_mark(command),
            &command_subject(command),
            command_outcome(command),
        ));
        let skip_input: Vec<(&str, &str)> = heredocs[index]
            .iter()
            .map(|heredoc| (heredoc.op.as_str(), heredoc.target.as_str()))
            .collect();
        for redirect in &redirects[index] {
            if redirect.verdict == RedirectVerdict::Input
                && skip_input.contains(&(redirect.op.as_str(), redirect.target.as_str()))
            {
                continue;
            }
            let (mark, outcome) = redirect_outcome(&redirect.verdict);
            lines.push(reading_line(
                2,
                mark,
                &format!("{} {}", redirect.op, redirect.target),
                outcome,
            ));
        }
        for heredoc in &heredocs[index] {
            let (mark, outcome) = heredoc_outcome(heredoc.action);
            lines.push(reading_line(
                2,
                mark,
                &format!("{} {}", heredoc.op, heredoc.target),
                outcome,
            ));
        }
    }
    for redirect in &trace.redirects {
        if trace
            .commands
            .iter()
            .any(|command| command.text == redirect.command)
        {
            continue;
        }
        let (mark, outcome) = redirect_outcome(&redirect.verdict);
        lines.push(reading_line(
            0,
            mark,
            &format!("{} {}", redirect.op, redirect.target),
            &format!("{outcome} (on `{}`)", redirect.command),
        ));
    }
    lines
}

/// Whether the evaluation section has anything to report.
fn any_rule_decided(trace: &Trace) -> bool {
    trace
        .commands
        .iter()
        .any(|command| command.deny.is_some() || command.ask.is_some() || command.allow.is_some())
        || !trace.redirects.is_empty()
        || !trace.heredocs.is_empty()
}

fn owned_redirects(trace: &Trace) -> Vec<Vec<&RedirectTrace>> {
    let mut owned: Vec<Vec<&RedirectTrace>> = vec![Vec::new(); trace.commands.len()];
    for redirect in &trace.redirects {
        if let Some(index) = trace
            .commands
            .iter()
            .position(|command| command.text == redirect.command)
        {
            owned[index].push(redirect);
        }
    }
    owned
}

fn owned_heredocs(trace: &Trace) -> Vec<Vec<&HeredocTrace>> {
    let mut owned: Vec<Vec<&HeredocTrace>> = vec![Vec::new(); trace.commands.len()];
    for heredoc in &trace.heredocs {
        if let Some(index) = trace
            .commands
            .iter()
            .position(|command| command.text == heredoc.command)
        {
            owned[index].push(heredoc);
        }
    }
    owned
}

fn reading_line(indent: usize, mark: Mark, subject: &str, outcome: &str) -> Line {
    vec![
        Span::new(Ink::Plain, " ".repeat(indent)),
        Span::new(mark.ink(), mark.glyph()),
        Span::new(Ink::Plain, " "),
        Span::new(Ink::Plain, subject.to_string()),
        Span::new(Ink::Dim, " -> "),
        Span::new(Ink::Plain, outcome.to_string()),
    ]
}

fn command_mark(command: &CommandTrace) -> Mark {
    if command.deny.is_some() {
        Mark::Deny
    } else if command.ask.is_some() {
        Mark::Ask
    } else if command.allow.is_some() {
        Mark::Allow
    } else {
        Mark::Neutral
    }
}

fn command_subject(command: &CommandTrace) -> String {
    let source = match command.source {
        CommandSource::Direct => return command.text.clone(),
        CommandSource::Subshell => "subshell",
        CommandSource::Substitution => "substitution",
        CommandSource::WrapperArg => "wrapper arg",
    };
    format!("{} ({source})", command.text)
}

fn command_outcome(command: &CommandTrace) -> &'static str {
    if command.deny.is_some() {
        "deny"
    } else if command.ask.is_some() {
        "ask"
    } else if command.allow.is_some() {
        "allow"
    } else if command.wrapper {
        "wrapper"
    } else {
        "no rule"
    }
}

fn redirect_outcome(verdict: &RedirectVerdict) -> (Mark, &'static str) {
    match verdict {
        RedirectVerdict::Input => (Mark::Neutral, "input, no check"),
        RedirectVerdict::FdDup => (Mark::Allow, "fd dup"),
        RedirectVerdict::Safe => (Mark::Allow, "safe target"),
        RedirectVerdict::Allowed => (Mark::Allow, "every target allowed"),
        RedirectVerdict::Refused(PolicyAction::Allow) => (Mark::Allow, "policy allows"),
        RedirectVerdict::Refused(PolicyAction::Ask) => (Mark::Ask, "policy asks"),
        RedirectVerdict::Refused(PolicyAction::Deny) => (Mark::Deny, "policy denies"),
    }
}

fn heredoc_outcome(action: PolicyAction) -> (Mark, &'static str) {
    match action {
        PolicyAction::Allow => (Mark::Allow, "policy allows"),
        PolicyAction::Ask => (Mark::Ask, "policy asks"),
        PolicyAction::Deny => (Mark::Deny, "policy denies"),
    }
}

fn part_line(number: usize, part: &Part) -> Line {
    vec![
        Span::new(Ink::Plain, "  ".repeat(part.depth)),
        Span::new(Ink::Plain, format!("{number}. ")),
        Span::new(Ink::Plain, part.text.clone()),
        Span::new(Ink::Dim, format!(" ({})", part_label(&part.kind))),
    ]
}

fn part_label(kind: &PartKind) -> &'static str {
    match kind {
        PartKind::Program => "program",
        PartKind::Arg => "arg",
        PartKind::Assignment => "assignment",
        PartKind::Keyword => "keyword",
        PartKind::Operator => "operator",
        PartKind::Redirect => "redirect",
        PartKind::Group(GroupKind::Subshell) => "group (subshell)",
        PartKind::Group(GroupKind::Substitution) => "group (substitution)",
        PartKind::Group(GroupKind::Backtick) => "group (backtick)",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use lofi_code::policy::engine::ResolvedPolicy;
    use lofi_code::policy::{defaults, explain::explain};
    use lofi_types::{CommandEntry, MatchMode, ShellPolicyConfig};

    fn render_text(policy: &ResolvedPolicy, command: &str, width: Option<usize>) -> String {
        let lines = build(&explain(policy, command), width);
        let mut out = String::new();
        for line in &lines {
            for span in line {
                out.push_str(&span.text);
            }
            out.push('\n');
        }
        out
    }

    fn default_policy() -> ResolvedPolicy {
        defaults::resolve(&ShellPolicyConfig::default())
    }

    fn sleep_policy() -> ResolvedPolicy {
        defaults::resolve(&ShellPolicyConfig {
            allow: vec![CommandEntry {
                match_str: "sleep".into(),
                mode: MatchMode::Prefix,
            }],
            ..ShellPolicyConfig::default()
        })
    }

    /// Each tool gets its own section, even when both answer the same way.
    #[test]
    fn each_tool_gets_its_own_section() {
        let text = render_text(&default_policy(), "git log | grep fix && echo done", None);
        assert!(
            text.contains("lofi.bash: ✗ steer (overridable)\n"),
            "{text}"
        );
        assert!(
            text.contains("lofi.jobSpawn: ✗ steer (overridable)\n"),
            "{text}"
        );
        assert_eq!(text.matches("Steering:").count(), 2, "{text}");
    }

    /// The sleep rule covers bash alone, so the two sections differ.
    #[test]
    fn a_tool_scoped_rule_leaves_the_other_tool_its_own_outcome() {
        let text = render_text(&sleep_policy(), "sleep 5", None);
        assert!(
            text.contains("lofi.bash: ✗ steer (overridable)\n"),
            "{text}"
        );
        assert!(
            text.contains("▌ Steering: this command is a foreground sleep."),
            "{text}"
        );
        assert!(text.contains("lofi.jobSpawn: ✓ allow\n"), "{text}");
        assert!(
            text.contains("▌ steering rule `sleep` covers lofi.bash only\n"),
            "{text}"
        );
    }

    /// An unmatched command has no evaluation section.
    #[test]
    fn an_unmatched_command_omits_the_evaluation_section() {
        let text = render_text(&default_policy(), "curl -X POST https://example.com/", None);
        assert!(text.contains("lofi.bash: ? ask\n"), "{text}");
        assert!(!text.contains("Policy evaluation:"), "{text}");
    }

    /// The layout of the documented sample.
    #[test]
    fn a_deny_card_reads_as_a_plain_block() {
        let text = render_text(&default_policy(), "sudo ls", None);
        assert_eq!(
            text,
            "$ sudo ls\n\
             \n\
             Tokens:\n\
             1. sudo (program)\n\
             2. ls (arg)\n\
             \n\
             Policy evaluation:\n\
             ✗ sudo ls -> deny\n\
             \n\
             lofi.bash: ✗ deny\n\
             ▌ blocked by shell policy: denied: sudo (command: sudo ls)\n\
             \n\
             lofi.jobSpawn: ✗ deny\n\
             ▌ blocked by shell policy: denied: sudo (command: sudo ls)\n",
            "{text}"
        );
    }

    /// A terminal width wraps the quoted text; each line keeps the rail.
    #[test]
    fn a_terminal_width_wraps_the_quoted_text() {
        let text = render_text(&sleep_policy(), "sleep 5", Some(60));
        let prefix = "▌ ";
        let mut wrapped = 0;
        for line in text.lines() {
            assert!(line.width() <= 60, "{line}");
            if line.starts_with(prefix) {
                wrapped += 1;
            }
        }
        assert!(wrapped > 2, "{text}");
    }
}
