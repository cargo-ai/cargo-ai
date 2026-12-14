//! Rebuild the private static library when its definition changes.
mod build_support;
#[path = "src/generated_capabilities/record.rs"]
mod generated_capability_record;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(cargo_ai_cli)");
    println!("cargo:rerun-if-env-changed=CARGO_AI_SCAFFOLD_SHA256");
    println!("cargo:rerun-if-changed=build.rs");
    // Standalone source builds use Cargo's ordinary file tracking.
    if std::env::var_os("CARGO_AI_SCAFFOLD_SHA256").is_none() {
        println!("cargo:rerun-if-changed=../.agentcfg");
    }
    let config = std::fs::read_to_string("../.agentcfg")?;
    use sha2::{Digest, Sha256};
    let (mut model, _) = build_support::generate_agent_parts(&config)?;
    let digest: [u8; 32] = Sha256::digest(model.as_bytes()).into();
    model.push_str(&format!(
        "\npub const MODEL_DIGEST: [u8; 32] = {digest:?};\n"
    ));
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("agent_model.rs"), model)?;
    Ok(())
}
