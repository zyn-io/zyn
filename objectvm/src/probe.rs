//! For the activation scan only (`zyn-activation-scan`, `ops/infra-activation-scan.sh`):
//! switch one gated rule on, on this thread, to ask "would this intent have
//! gone differently had the rule been active when it was applied?".
//!
//! Nothing in the node, a replica, ZynScan or any other consensus path sets
//! it. With nothing forced — always, outside a scan — every gate is exactly
//! its activation epoch (`hardening_from`, `exit_rules_from`, `witness_from`),
//! so this moves no root. It is thread-local, so a scan in one thread cannot
//! reach a VM applying intents in another, and [`Forced`] puts back what was
//! there when it is dropped.

use std::cell::Cell;

/// The rules a live chain takes at an activation epoch (DECISIONS §194.4),
/// one per place the VM asks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Gate {
    /// A listing priced above `MAX_LISTING_PRICE` is refused (VM-1).
    ListingPrice,
    /// A listed item's nullifier stays reserved to it, through a cancel,
    /// until the item moves (VM-3).
    ListingNullifiers,
    /// A note ciphertext longer than `MAX_NOTE_CIPHERTEXT` is refused (RPC-2).
    Ciphertext,
    /// Items unbacked sale credit paid for are recorded, and draw the floor
    /// only as far as real ZEC went in (R-econ-1).
    CreditItems,
    /// A sale's credit, once unbacked, stays unbacked (R-econ-1).
    CreditStaysUnbacked,
    /// Exits in whole base units, and ZEC exits at least `MIN_ZEC_EXIT_ZAT` (VM-2).
    ExitRules,
    /// The witnessed-note ops (offline payments).
    Witness,
    /// Programs: deploy, call, fund, upgrade, upload, and their terms.
    Programs,
}

impl Gate {
    pub const ALL: [Gate; 8] = [
        Gate::ListingPrice,
        Gate::ListingNullifiers,
        Gate::Ciphertext,
        Gate::CreditItems,
        Gate::CreditStaysUnbacked,
        Gate::ExitRules,
        Gate::Witness,
        Gate::Programs,
    ];

    fn bit(self) -> u32 {
        1 << (self as u32)
    }

    /// A short name for reports and the proposal file.
    pub fn name(self) -> &'static str {
        match self {
            Gate::ListingPrice => "listing-price-cap",
            Gate::ListingNullifiers => "listing-nullifiers",
            Gate::Ciphertext => "ciphertext-cap",
            Gate::CreditItems => "credit-items-and-floor",
            Gate::CreditStaysUnbacked => "credit-stays-unbacked",
            Gate::ExitRules => "exit-rules",
            Gate::Witness => "witness",
            Gate::Programs => "programs",
        }
    }

    /// The activation constant that switches this rule on, by its path.
    pub fn constant(self, chain_id: u32) -> &'static str {
        let main = chain_id == 26460;
        match self {
            Gate::ExitRules if main => "objectvm::MAINNET_EXIT_RULES_FROM",
            Gate::ExitRules => "objectvm::TESTNET_EXIT_RULES_FROM",
            Gate::Witness if main => "objectvm::witness::MAINNET_WITNESS_FROM",
            Gate::Witness => "objectvm::witness::TESTNET_WITNESS_FROM",
            Gate::Programs if main => "objectvm::programs::MAINNET_PROGRAMS_FROM",
            Gate::Programs => "objectvm::programs::TESTNET_PROGRAMS_FROM",
            _ if main => "objectvm::MAINNET_HARDENING_FROM",
            _ => "objectvm::TESTNET_HARDENING_FROM",
        }
    }
}

thread_local! {
    static FORCED: Cell<u32> = const { Cell::new(0) };
}

/// Whether `g` is forced on, on this thread. False everywhere but in a scan.
pub(crate) fn forced(g: Gate) -> bool {
    FORCED.with(|f| f.get() & g.bit() != 0)
}

/// While this lives, the gates it was made with are on, on this thread.
#[must_use = "the gates are forced only while this guard lives"]
pub struct Forced {
    before: u32,
}

/// Force `gates` on, on this thread, until the guard is dropped.
pub fn force(gates: &[Gate]) -> Forced {
    let add = gates.iter().fold(0, |a, g| a | g.bit());
    let before = FORCED.with(|f| {
        let b = f.get();
        f.set(b | add);
        b
    });
    Forced { before }
}

impl Drop for Forced {
    fn drop(&mut self) {
        FORCED.with(|f| f.set(self.before));
    }
}

/// Whether any gate is forced on this thread (for the scan's own checks).
pub fn any_forced() -> bool {
    FORCED.with(|f| f.get() != 0)
}
