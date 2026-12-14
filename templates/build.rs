//! Build-time codegen entrypoint for scaffolded agents.
//!
//! Logic is shared with the root crate build via `build_support.rs`.
#[path = "runtime/build_support.rs"]
mod build_support;
#[path = "runtime/src/generated_capabilities/record.rs"]
mod generated_capability_record;

fn main() -> Result<(), build_support::BuildError> {
    println!("cargo:rustc-check-cfg=cfg(cargo_ai_cli)");
    // Cargo's default file scan can omit the hidden definition. Keep the
    // executable's provenance and the library's typed model in sync.
    for input in [
        ".agentcfg",
        "Cargo.toml",
        "build.rs",
        "runtime",
        "src",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    build_support::run_agent_codegen_with_build_provenance()
}
