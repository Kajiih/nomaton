//! Layer 3 deterministic verification, diff parsing, anti-cheat, VCS rollback,
//! Markdown doc checks, infrastructure-fault classification, and Inquisitor triage.

omnicoach_arch::architecture_component!(Verify);

pub mod anticheat;
pub mod diff;
pub mod fault;
pub mod inquisitor;
pub mod markdown;
pub mod parsers;
pub mod path;
pub mod runner;
pub mod vcs;
