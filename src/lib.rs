//! Canonical machine-native virtual machine and execution runtime for MNCS.
//!
//! The VM executes compiler-produced MNCS VM artifacts while preserving
//! runtime-relevant semantics: artifact identity, call identity, explicit
//! effects, capabilities, resource bounds, structured failure,
//! execution-local memory, and evidence-bearing observations.
//!
//! [`artifact`] defines the canonical artifact contract (`mncs.vm.artifact/1`).
//! [`admit`] loads and admits artifacts with typed refusals. [`engine`]
//! is the reference execution core over admitted artifacts. [`capability`]
//! enforces authority at the effect boundary; [`resource`] enforces
//! budgets; [`outcome`] and [`evidence`] make results machine-readable.
//! Development harnesses use the compiler-owned direct emitter; no research
//! artifact conversion remains in this crate.

mod admission_policy;
pub mod admit;
pub mod artifact;
mod call_resolution_policy;
pub mod capability;
pub mod debug;
pub mod engine;
pub mod evidence;
mod fast_engine;
pub mod harness;
pub mod outcome;
mod outcome_policy;
pub mod resource;
pub mod session;
pub mod value;
