//! Architectural component catalog and Directed Acyclic Graph (DAG) contract.
//!
//! Defines [`ArchitectureComponent`] and compile-time topological acyclicity assertions via
//! [`omnicoach_arch::define_architecture!`]. Intra-crate component edges, module completeness, and
//! external crate ownership are enforced by `omnicoach arch`; `tests/architecture_conformance.rs`
//! enforces the `#[doc(hidden)]`-only `src/lib.rs` surface and `crates/nomaton-py` boundary.

omnicoach_arch::architecture_component!(Architecture);

omnicoach_arch::define_architecture! {
    /// Architectural component catalog and compile-time DAG assertions (`architecture`).
    Architecture => [],
    /// Layer 0 pure domain types, validated newtypes, wire contracts, and crate error enum (`model`).
    Model => [] (owns_external: ["schemars", "serde", "serde_json", "strum", "thiserror"]) (modules: {
        ids   => [],
        error => [ids],
        graph => [ids],
        wire  => [ids, graph],
    }),
    /// Layer 0 standalone fail-closed `PreToolUse` write-boundary hook (`hooks`).
    Hooks => [] (owns_external: ["serde", "serde_json"]),
    /// Layer 1 immutable reducible control-flow graph and bounded loop counters (`graph`).
    Graph => [Model] (owns_external: ["petgraph", "serde"]),
    /// Layer 1 ref-free draft 2020-12 JSON Schema emitter and recursive strictness verifier (`schema`).
    Schema => [Model] (owns_external: ["schemars", "serde", "serde_json"]),
    /// Layer 1 exclusively locked atomic checkpoint and SHA-256 artifact persistence (`storage`).
    Storage => [Model] (owns_external: ["fs2", "serde", "serde_json", "sha2", "tempfile"]),
    /// Layer 1 pure declarative workflow graph presets (`presets`).
    Presets => [Model] (owns_external: ["clap", "strum"]),
    /// Layer 1 authoritative Tier-0 capability-envelope matrix and strict plugin validator (`policy`).
    Policy => [Model, Hooks] (owns_external: ["serde", "serde_json", "serde_saphyr"]),
    /// Layer 2 CLI JSON effect, result, resume, and oracle wire envelopes (`ipc`).
    Ipc => [Model, Schema] (owns_external: ["serde", "serde_json"]),
    /// Layer 3 multi-ecosystem oracles, diff/anti-cheat, Markdown checks, Inquisitor grounding, and VCS rollback (`verify`).
    Verify => [Model, Ipc] (owns_external: ["regex", "rustix", "serde", "sha2", "tempfile"]) (modules: {
        diff       => [],
        fault      => [],
        parsers    => [],
        path       => [],
        runner     => [],
        anticheat  => [diff, parsers],
        inquisitor => [path],
        markdown   => [path],
        vcs        => [diff],
    }),
    /// Layer 4 convergence state machine, prompt assembly, transition handlers, and locked kernel (`engine`).
    Engine => [Model, Graph, Schema, Storage, Presets, Ipc, Verify] (owns_external: ["serde", "serde_json", "tracing"]) (modules: {
        converge    => [],
        state       => [converge],
        prompts     => [converge, state],
        transitions => [converge, prompts, state],
        kernel      => [prompts, state, transitions],
    }),
    /// Layer 5 thin `clap` CLI and EPIPE-safe dispatch (`cli`).
    Cli => [Model, Hooks, Schema, Presets, Policy, Ipc, Verify, Engine] (owns_external: ["clap", "serde", "serde_json", "tracing_subscriber"]),
    /// Thin binary executable entrypoint (`src/bin/nomaton.rs`).
    Bin => [Cli],
}
