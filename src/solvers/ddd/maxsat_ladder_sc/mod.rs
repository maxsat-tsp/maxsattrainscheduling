//! MaxSAT-DDD with ladder encoding + SC AMO + precedence preprocessing —
//! the thesis main solver (Chapter 3 of the thesis).
//!
//! Module layout:
//! - [`settings`] — `MaxSatDddLadderScSettings` + tunable constants.
//! - [`sc_amo`] — Contribution 1: SC AMO encoding helpers
//!                (`add_sc_amo`, `add_hybrid_amo`, Tseitin
//!                helpers `get_delay_lit_at` and `build_active_lit`).
//! - [`precedence`] — Contribution 2: precedence-graph propagation
//!                    (`add_fixed_precedence_row`, `propagate_precedence`).
//! - [`solve`] — main DDD loop, common types, cost-tree integration.
//!
//! The public API of this module is the `solve*` entry points and
//! `MaxSatDddLadderScSettings`, both re-exported here for compatibility
//! with the old flat-file layout.

mod aglr;
mod precedence;
mod resource_orders;
mod order_cycles;
mod order_paths;
mod order_split;
mod sc_amo;
mod settings;
mod hardening;
mod core_minimize;
mod intrinsic_am1;
mod core_exhaust;
mod unary_gac;
#[cfg(test)]
mod backend_tests;
mod solve;
mod progress;
pub use progress::{Rc2Progress,Rc2Checkpoint};

pub use settings::{
    AglrSettings, AssumptionStrategy, MaxSatDddLadderScSettings, RefinementPolicy,
    RescueProgressPolicy,
};
pub(crate) use solve::solve_threshold_session;
pub(crate) use unary_gac::UnaryGacMode;
pub use solve::{
    solve, solve_debug, solve_debug_with_settings, solve_with_settings, solve_bound_diagnostic,
    solve_cost_threshold, solve_with_progress, BoundDiagnostic, IterationType, SolveStats,
};
