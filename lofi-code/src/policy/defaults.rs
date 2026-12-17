use lofi_types::{CommandEntry, MatchMode, WrapperKind, WrapperRuleConfig};

use super::engine::ResolvedPolicy;
use super::extract::build_wrapper_map;

fn standard_wrappers() -> Vec<WrapperRuleConfig> {
    vec![
        WrapperRuleConfig {
            name: "bash".into(),
            kind: WrapperKind::ShellC,
        },
        WrapperRuleConfig {
            name: "sh".into(),
            kind: WrapperKind::ShellC,
        },
        WrapperRuleConfig {
            name: "zsh".into(),
            kind: WrapperKind::ShellC,
        },
        WrapperRuleConfig {
            name: "dash".into(),
            kind: WrapperKind::ShellC,
        },
        WrapperRuleConfig {
            name: "ksh".into(),
            kind: WrapperKind::ShellC,
        },
        WrapperRuleConfig {
            name: "sudo".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "doas".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "time".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "nohup".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "nice".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "chroot".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "timeout".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "setsid".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "command".into(),
            kind: WrapperKind::UtilityOperand,
        },
        WrapperRuleConfig {
            name: "env".into(),
            kind: WrapperKind::Env,
        },
        WrapperRuleConfig {
            name: "xargs".into(),
            kind: WrapperKind::Xargs,
        },
        WrapperRuleConfig {
            name: "docker".into(),
            kind: WrapperKind::DockerRun,
        },
        WrapperRuleConfig {
            name: "podman".into(),
            kind: WrapperKind::DockerRun,
        },
    ]
}

fn universal_deny() -> Vec<CommandEntry> {
    vec![
        entry("sudo", MatchMode::Prefix),
        entry("doas", MatchMode::Prefix),
        entry("kill", MatchMode::Prefix),
        entry("killall", MatchMode::Prefix),
        entry("pkill", MatchMode::Prefix),
        entry("find /", MatchMode::Prefix),
        entry("find /nix", MatchMode::Prefix),
        entry("find /home", MatchMode::Prefix),
        entry("find /etc", MatchMode::Prefix),
        entry("find /var", MatchMode::Prefix),
        entry("find /usr", MatchMode::Prefix),
        entry("find /proc", MatchMode::Prefix),
        entry("find /sys", MatchMode::Prefix),
    ]
}

fn entry(match_str: &str, mode: MatchMode) -> CommandEntry {
    CommandEntry {
        match_str: match_str.into(),
        mode,
    }
}

/// Configured entries in file order, then the shipped rules no entry replaces
/// or turns off.
fn steering_rules(configured: &[lofi_types::SteerEntry]) -> Vec<super::steer::SteerRule> {
    let keys = |enabled: bool| -> Vec<String> {
        configured
            .iter()
            .filter(|entry| entry.enabled == enabled)
            .filter_map(super::steer::entry_key)
            .collect()
    };
    let disabled = keys(false);
    let defined: Vec<super::steer::SteerRule> = configured
        .iter()
        .filter(|entry| entry.enabled)
        .filter_map(super::steer::SteerRule::from_entry)
        .collect();
    let defined_keys = keys(true);
    let mut rules = defined;
    rules.extend(
        super::steer::builtin_rules()
            .into_iter()
            .filter(|rule| !disabled.iter().any(|key| key == rule.name()))
            .filter(|rule| !defined_keys.iter().any(|key| key == rule.name())),
    );
    rules
}

/// A command with no `[[allow]]` rule fails closed to `ask`; the only
/// built-in approval rules are the universal denials.
#[must_use]
pub fn resolve(config: &lofi_types::ShellPolicyConfig) -> ResolvedPolicy {
    let mut deny = universal_deny();
    deny.extend(config.deny.clone());

    let mut wrappers = standard_wrappers();
    wrappers.extend(config.wrappers.clone());

    ResolvedPolicy {
        allow: config.allow.clone(),
        ask: config.ask.clone(),
        deny,
        steering: steering_rules(&config.steer),
        wrappers: build_wrapper_map(&wrappers),
        redirects: config.redirects.clone(),
        heredocs: config.heredocs.clone(),
        yolo: config.yolo,
    }
}
