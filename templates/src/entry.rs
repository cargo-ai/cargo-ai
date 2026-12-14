mod args;

#[cfg(not(test))]
use agent_runtime::*;

#[cfg(not(test))]
pub mod providers {
    pub mod thinking {
        pub use agent_runtime::ThinkingSetting;
    }
}

include!(concat!(env!("OUT_DIR"), "/agent_values.rs"));

// Generated workspace tests also exercise private runtime functions.
#[cfg(test)]
include!("../runtime/src/runtime.rs");

fn agent_identity() -> AgentIdentity {
    AgentIdentity {
        definition_sha256: AGENT_DEFINITION_SHA256,
        generator: GENERATED_BY_CARGO_AI_VERSION,
        package_revision: env!("CARGO_PKG_VERSION"),
        package_id: PORTABLE_PACKAGE_ID,
        hosted_source_id: PORTABLE_HOSTED_SOURCE_ID,
        package_version: PORTABLE_PACKAGE_VERSION,
        hosted_version_id: PORTABLE_HOSTED_VERSION_ID,
        agent_key: PORTABLE_AGENT_KEY,
    }
}

fn main() {
    #[cfg(all(windows, not(test)))]
    agent_runtime::dispatch_windows_helper();
    #[cfg(all(windows, test))]
    crate::foreground_exec::dispatch_windows_helper();
    let cmd_args = args::build_cli();
    let data = agent_data();
    execute(cmd_args, agent_identity(), data);
}

fn agent_data() -> AgentData {
    AgentData {
        inputs,
        runtime_var_specs,
        actions,
        action_execution,
    }
}
