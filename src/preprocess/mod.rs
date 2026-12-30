//! CNF preprocessing passes applied before compilation.
//!
//! Every pass here is crate-internal, reached through [`crate::bundle`]; the
//! passes are not a published API and their signatures change with the
//! preprocessing, not with a compatibility promise.
//!
//! Passes fall into three soundness classes, and each pass documents which one
//! it provides:
//! - **Equivalence-preserving** (e.g. unit propagation, equivalence
//!   substitution): preserve the Boolean function exactly. Eliminated variables
//!   are retained as unit clauses so the vtree variable set is unchanged.
//! - **Count-preserving**: preserve the model COUNT (not necessarily the
//!   function) under the instance's counting semantics.
//! - **Projection-aware**: preserve the projected count under the track's
//!   show/projection semantics.
//!
//! The public items are the two variable correspondences a consumer reads out
//! of `preprocess.json` — [`VarMap`], reduced→original, and [`OriginalMap`],
//! original→reduced, whose entries are [`OriginalTarget`] — the marked-gate
//! definitions [`GateMarks`] and [`GateDefinition`], and [`ArjunOptions`] with
//! [`ArjunEffort`], [`ArjunSbva`] and [`OracleCaps`], which is what
//! [`RunConfig`](crate::config::RunConfig) carries for the Arjun stage.

/// What a pass on the preprocessing clock may spend, and what it has spent.
pub(crate) mod allowance;
pub(crate) mod arjun;
mod arjun_lib;
mod backbone;
mod backbone_pipeline;
pub(crate) mod bve_project;
/// CaDiCaL driving helpers: the wall-clock terminator and its movable deadline.
pub(crate) mod cadical;
/// Safe bindings to the one CaDiCaL in the process.
pub(crate) mod cadical_ffi;
mod dve;
pub(crate) mod enumerate;
mod equivalence;
/// Hard wall-clock enforcement for uninterruptible native work: runs a closure
/// in a forked child and SIGKILLs it at its deadline.
mod fork_budget;
/// The codec carrying a forked child's result back across the process boundary.
mod fork_payload;
mod fork_result;
mod gates;
/// Clauses a component implies, found over the vtree built for it.
pub(crate) mod implicates;
/// Gates no constraint needs as a variable.
mod inline;
/// Marked gates set apart from the clauses the plain count preprocesses.
pub(crate) mod marks;
mod meter;
/// Models drawn with CaDiCaL, and minimal repairs of them.
pub(crate) mod models;
/// The forced literals and equivalences of a formula made of XORs.
mod parity;
mod pipelines;
/// Unified probing engine: one CaDiCaL session shared between backbone and
/// equivalence detection, and the only such path there is.
mod probe_engine;
pub(crate) mod projected;
mod renumber;
pub(crate) mod simplify;
mod tarjan;
pub(crate) mod unit_propagation;
mod var_map;
pub(crate) mod weighted_lift;

pub use arjun::{ArjunEffort, ArjunOptions, ArjunSbva, OracleCaps};
#[doc(hidden)]
pub use inline::{InlineMarks, inline_marks};
pub use var_map::{OriginalMap, OriginalTarget, VarMap};

/// `clauses` with every variable of a binary equivalence class replaced by the
/// class's smallest variable; the number of variables stays the same.
#[doc(hidden)]
pub fn substitute_equivalences(
    clauses: Vec<crate::cnf::Clause>,
    num_vars: u32,
) -> Vec<crate::cnf::Clause> {
    let formula = crate::cnf::CnfFormula::from_parts(num_vars, clauses);
    equivalence::extract_equivalences_with_mapping(&formula)
        .0
        .formula
        .into_clauses()
}

/// Unit propagation of `clauses`: the clauses left and the literals forced.
#[doc(hidden)]
pub fn propagate_units(
    clauses: &[crate::cnf::Clause],
    num_vars: u32,
) -> (Vec<crate::cnf::Clause>, Vec<crate::cnf::Literal>) {
    unit_propagation::propagate(clauses, num_vars)
}

pub(crate) use arjun_lib::export_learned_clauses_enabled;
pub(crate) use backbone_pipeline::BackboneStats;
pub(crate) use dve::{DualCnf, build_dual_cnf_with_indicators};
pub use marks::{GateDefinition, GateMarks};
// What the pipeline above returns, beside it: a caller outside `pipelines` can
// name the type it is handed rather than only the fields it reads off it.
pub(crate) use pipelines::PipelineOutput;

/// The Arjun options a default configuration takes from the environment.
///
/// Each variable is read beside the parser that owns its spellings; this is
/// where the answers are collected, so
/// [`RunConfig::from_env_defaults`](crate::config::RunConfig::from_env_defaults)
/// asks preprocessing once instead of naming preprocessing's variables itself.
/// A field with no variable — [`OracleCaps::plain`] — keeps its default here.
///
/// # Errors
///
/// [`VitriError::Env`](crate::error::VitriError::Env) naming whichever variable
/// is set to a value its parser rejects.
pub(crate) fn env_defaults() -> Result<ArjunOptions, crate::error::VitriError> {
    let default = ArjunOptions::default();
    Ok(ArjunOptions {
        effort: arjun_lib::resolve_arjun_effort()?,
        sbva: ArjunSbva::from_env()?,
        oracle_max_vars: OracleCaps {
            projected: Some(arjun_lib::projected_oracle_max_vars(
                "VITRI_PMC_ARJUN_ORACLE_MAX_VARS",
                arjun_lib::PROJECTED_ORACLE_MAX_VARS_DEFAULT,
            )?),
            weighted_projected: Some(arjun_lib::projected_oracle_max_vars(
                "VITRI_PWMC_ARJUN_ORACLE_MAX_VARS",
                arjun_lib::WEIGHTED_PROJECTED_ORACLE_MAX_VARS_DEFAULT,
            )?),
            ..default.oracle_max_vars
        },
        keep_overrun: arjun_lib::keep_overrun_enabled()?,
        seed: crate::env::parse("VITRI_ARJUN_SEED", default.seed, "a seed, a whole number")?,
        export_learned_clauses: export_learned_clauses_enabled()?,
        skip_monotone: crate::env::env_flag("VITRI_ARJUN_SKIP_MONOTONE")?,
        ..default
    })
}

#[cfg(test)]
mod tests;
