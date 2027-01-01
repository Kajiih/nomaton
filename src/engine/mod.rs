//! Layer 4 convergence loop, prompt builder, and effect-yielding kernel.
//!
//! Depends strictly downward on Layers 0–3 (`model`, `schema`, `graph`,
//! `presets`, `ipc`, `storage`, and `verify`).

omnicoach_arch::architecture_component!(Engine);

pub mod converge;
pub mod kernel;
mod prompts;
pub mod state;
mod transitions;
