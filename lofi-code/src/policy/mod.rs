//! The engine parses bash command strings structurally (never string-matching
//! the raw input), evaluates every sub-command against an allow/ask/deny
//! policy table, and returns a Decision. Fails closed to ask on parse
//! errors or unmatched commands.

pub mod auto_mode;
pub mod decision;
pub mod defaults;
pub mod engine;
pub mod explain;
pub mod extract;
pub mod steer;
pub mod token;

pub use engine::{Decision, ResolvedPolicy};
pub use extract::WrapperRuleMap;
pub use steer::{refusal, SteerRule, SteeringRefusal, SLEEP_OPT_OUT, STEER_OPT_OUT};

/// The built-in mode when no mode is set: `AskAuto` when auto mode is
/// configured, otherwise `AskManual`.
#[must_use]
pub fn default_mode(auto_available: bool) -> lofi_types::BashApprovalMode {
    if auto_available {
        lofi_types::BashApprovalMode::AskAuto
    } else {
        lofi_types::BashApprovalMode::AskManual
    }
}

/// Shared handle to the approval mode in effect. `[bash] approval` and
/// `--approval` seed it, and the `/policy` picker changes it for the
/// session.
#[derive(Debug, Clone, Default)]
pub struct PolicyOverride(std::sync::Arc<std::sync::Mutex<Option<lofi_types::BashApprovalMode>>>);

impl PolicyOverride {
    /// Apply a dialog choice. `None` restores the built-in default.
    pub fn set(&self, mode: Option<lofi_types::BashApprovalMode>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    #[must_use]
    pub fn current(&self) -> Option<lofi_types::BashApprovalMode> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The picked mode, or the startup default when no pick was made.
    #[must_use]
    pub fn effective(&self, auto_available: bool) -> lofi_types::BashApprovalMode {
        self.current()
            .unwrap_or_else(|| default_mode(auto_available))
    }
}

/// Shared count of bash calls the shell policy held back. The executor owns
/// one for the run, which every tool session shares and a print run reads
/// when the run ends. Each exec call also gets its own, on its `ExecCtx`.
#[derive(Debug, Clone, Default)]
pub struct RefusalCount(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl RefusalCount {
    /// Count one command the policy refused.
    pub fn record(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}
