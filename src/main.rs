//! Binary entrypoint for `cargo-ai`.
//!
//! This file intentionally stays thin: it parses CLI arguments and dispatches
//! into command modules, while command behavior lives in `src/commands/*`.
// Legacy renderers remain active unless the caller selects a machine contract.
// Domain adapters provide structured facts; human text is never parsed as data.
macro_rules! println {
    ($($arg:tt)*) => { if !crate::commands::machine::selected() { std::println!($($arg)*); } };
}
macro_rules! print {
    ($($arg:tt)*) => { if !crate::commands::machine::selected() { std::print!($($arg)*); } };
}
macro_rules! eprintln {
    ($($arg:tt)*) => { if !crate::commands::machine::selected() { std::eprintln!($($arg)*); } };
}
mod agent_builder;
mod args;
mod cargo_ai_metadata;
mod commands;
mod config;
mod credentials;
#[path = "../templates/definition_validation.rs"]
mod definition_validation;
use definition_validation::business_schema;
#[path = "../templates/src/execution_policy.rs"]
mod execution_policy;
#[path = "../templates/src/foreground_exec.rs"]
mod foreground_exec;
mod generated_capabilities;
#[cfg(test)]
#[path = "generated_capabilities/record.rs"]
mod generated_capability_record;
mod infra_api;
mod providers;
#[path = "../templates/src/role_child.rs"]
mod role_child;
#[path = "../templates/src/role_contract.rs"]
mod role_contract;
#[path = "../templates/src/role_runtime.rs"]
mod role_runtime;
#[path = "../templates/src/role_session.rs"]
mod role_session;
#[path = "../templates/src/role_transport.rs"]
mod role_transport;
mod runtime_definition;
mod schema_version;
mod ui;
mod update_check;
#[path = "../templates/src/usage_analytics.rs"]
mod usage_analytics;
mod usage_analytics_cli;
mod usage_attribution;
#[path = "../templates/src/usage_backup.rs"]
mod usage_backup;
mod usage_backup_cli;
mod usage_backup_host;
mod usage_log;
mod usage_store;
mod web_resources;

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process;

include!(concat!(env!("OUT_DIR"), "/agent_model.rs"));
include!(concat!(env!("OUT_DIR"), "/cli_run_runtime_capabilities.rs"));

fn executable_revision() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn should_run_automatic_update_check(
    automatic_persistence_allowed: bool,
    has_subcommand: bool,
) -> bool {
    automatic_persistence_allowed && has_subcommand
}

// The private Windows launcher must run before the application runtime.
fn main() {
    #[cfg(windows)]
    crate::foreground_exec::dispatch_windows_helper();
    run();
}

#[tokio::main]
async fn run() {
    let cmd_args = args::build_cli();
    if let Some(exit) = commands::machine::dispatch(&cmd_args).await {
        if exit != 0 {
            process::exit(exit);
        }
        return;
    }
    // Explicit action inspection must stay passive, including in human mode.
    if let Some(actions) = cmd_args.subcommand_matches("actions") {
        match commands::client_actions::machine_run(actions) {
            Ok(value) => println!("{}", serde_json::to_string_pretty(&value).unwrap()),
            Err(error) => {
                eprintln!("{}: {}", error.code, error.message);
                process::exit(1);
            }
        }
        return;
    }
    // Validate scoped requests before any legacy startup writers.
    if let Some(run) = cmd_args.subcommand_matches("run") {
        if run.get_one::<String>("action").is_some()
            || run.contains_id("text_thinking")
            || run.get_flag("native_role_child")
            || execution_policy::inheritance_requested()
        {
            if !usage_analytics::scheduler::scope(commands::run::run(run)).await {
                process::exit(1);
            }
            return;
        }
    }
    if let Some(usage) = cmd_args.subcommand_matches("usage") {
        if matches!(usage.subcommand_name(), Some("cloud" | "retention")) {
            if !usage_analytics_cli::run(usage).await {
                process::exit(1);
            }
            return;
        }
        if let Some(backup) = usage.subcommand_matches("backup") {
            if !usage_backup_cli::run(backup).await {
                process::exit(1);
            }
            return;
        }
        if !commands::usage::run(usage) {
            process::exit(1);
        }
        return;
    }
    // Requirements inspection reads only explicit local declarations and must
    // run before home initialization, credential migration and update checks.
    if let Some(requirements) = cmd_args.subcommand_matches("requirements") {
        if !commands::requirements::run(requirements) {
            process::exit(1);
        }
        return;
    }
    // Installed guidance operates only on the selected project. Dispatch it
    // before home initialization, credential migration or network checks.
    let guidance_result = if let Some(sub_m) = cmd_args.subcommand_matches("guidance") {
        Some(commands::add::guidance::run_lifecycle(sub_m))
    } else {
        cmd_args
            .subcommand_matches("add")
            .and_then(|sub_m| sub_m.subcommand_matches("guidance"))
            .map(commands::add::guidance::run)
    };
    if let Some(succeeded) = guidance_result {
        if !succeeded {
            process::exit(1);
        }
        return;
    }

    // Validate secret input before automatic startup writers or credential
    // migration can change state. These commands require existing setup and
    // own their explicit persistence and completion reporting.
    if let Some(account) = cmd_args
        .subcommand_matches("account")
        .filter(|account| account.subcommand_matches("confirm").is_some())
    {
        if !commands::account::run(account).await {
            process::exit(1);
        }
        return;
    }
    if let Some(profile) = cmd_args.subcommand_matches("profile").filter(|profile| {
        profile.subcommand_matches("set").is_some()
            || profile.subcommand_matches("refresh-context").is_some()
    }) {
        if !commands::profile::run(profile) {
            process::exit(1);
        }
        return;
    }

    let cargo_ai_home = config::paths::cargo_ai_root();
    let cargo_ai_home_preexisting = cargo_ai_home.exists();
    let skip_update_check_for_invocation = cmd_args.get_flag("no_update_check");
    let mut automatic_persistence_allowed = true;

    match credentials::migration::run_legacy_credential_migration() {
        Ok(outcome) if outcome.changed() => {
            println!(
                "✅ Migrated legacy credentials: {} profile token(s), account tokens migrated: {}.",
                outcome.migrated_profile_tokens,
                if outcome.migrated_account_tokens {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        Ok(_) => {}
        Err(error) => {
            automatic_persistence_allowed = false;
            eprintln!(
                "⚠️ Skipping automatic Cargo AI config updates because startup config validation or legacy credential migration failed: {error}. Fix or restore the reported file, then retry."
            );
        }
    }

    // Metadata only powers local drift checks; project-local commands should not
    // look failed when a sandbox blocks best-effort user-home writes.
    if automatic_persistence_allowed {
        let suppress_missing_install_id =
            matches!(cmd_args.subcommand_name(), Some("run" | "agents"))
                && matches!(usage_store::tracking_enabled(), Ok(false));
        if let Err(error) =
            cargo_ai_metadata::persist_current_metadata_with_options(suppress_missing_install_id)
        {
            automatic_persistence_allowed = false;
            eprintln!(
                "⚠️ Skipping remaining automatic Cargo AI config updates because metadata persistence failed: {error}. Fix or restore the reported file, then retry."
            );
        }
    }

    if let Some(notice) = cargo_ai_home_initialization_notice(
        cargo_ai_home_preexisting,
        cargo_ai_home.exists(),
        &cargo_ai_home,
    ) {
        eprintln!("{notice}");
    }

    let command_succeeded = if let Some(sub_m) = cmd_args.subcommand_matches("version") {
        commands::version::run(sub_m).await
    } else {
        if should_run_automatic_update_check(
            automatic_persistence_allowed,
            cmd_args.subcommand_name().is_some(),
        ) {
            update_check::maybe_run_background_check(skip_update_check_for_invocation).await;
        }

        if let Some(sub_m) = cmd_args.subcommand_matches("run") {
            usage_analytics::scheduler::scope(commands::run::run(sub_m)).await
        } else if let Some(command_succeeded) = try_run_build(&cmd_args) {
            command_succeeded
        } else if let Some(command_succeeded) = try_run_package(&cmd_args) {
            command_succeeded
        } else if let Some(command_succeeded) = try_run_hatch(&cmd_args).await {
            command_succeeded
        } else if let Some(sub_m) = cmd_args.subcommand_matches("packages") {
            commands::packages::run(sub_m).await
        } else if let Some(sub_m) = cmd_args.subcommand_matches("agents") {
            commands::agents::run(sub_m).await
        } else if let Some(sub_m) = cmd_args.subcommand_matches("mail") {
            commands::mail::run(sub_m).await
        } else if let Some(sub_m) = cmd_args.subcommand_matches("add") {
            commands::add::run(sub_m)
        } else if let Some(sub_m) = cmd_args.subcommand_matches("tools") {
            commands::tools::run(sub_m)
        } else if let Some(sub_m) = cmd_args.subcommand_matches("init") {
            commands::init::run(sub_m)
        } else if let Some(sub_m) = cmd_args.subcommand_matches("new") {
            commands::new::run(sub_m)
        } else if let Some(sub_m) = cmd_args.subcommand_matches("account") {
            commands::account::run(sub_m).await
        } else if let Some(sub_m) = cmd_args.subcommand_matches("auth") {
            commands::auth::run(sub_m).await
        } else if let Some(sub_m) = cmd_args.subcommand_matches("profile") {
            commands::profile::run(sub_m)
        } else if let Some(sub_m) = cmd_args.subcommand_matches("credentials") {
            commands::credentials::run(sub_m)
        } else {
            eprintln!("❌ Provide subcommand.");
            false
        }
    };

    if matches!(cmd_args.subcommand_name(), Some("run" | "agents"))
        && std::env::var_os(usage_log::USAGE_ROOT_RUN_ID_ENV).is_none()
    {
        usage_backup::opportunistic().await;
    }
    if !command_succeeded {
        process::exit(1);
    }
}

#[cfg(feature = "developer-tools")]
fn try_run_build(cmd_args: &clap::ArgMatches) -> Option<bool> {
    cmd_args
        .subcommand_matches("build")
        .map(crate::commands::build::run)
}

#[cfg(not(feature = "developer-tools"))]
fn try_run_build(_cmd_args: &clap::ArgMatches) -> Option<bool> {
    None
}

#[cfg(feature = "developer-tools")]
fn try_run_package(cmd_args: &clap::ArgMatches) -> Option<bool> {
    cmd_args
        .subcommand_matches("package")
        .map(crate::commands::package::run)
}

#[cfg(not(feature = "developer-tools"))]
fn try_run_package(_cmd_args: &clap::ArgMatches) -> Option<bool> {
    None
}

#[cfg(feature = "developer-tools")]
async fn try_run_hatch(cmd_args: &clap::ArgMatches) -> Option<bool> {
    match cmd_args.subcommand_matches("hatch") {
        Some(sub_m) => Some(crate::commands::hatch::run(sub_m).await),
        None => None,
    }
}

#[cfg(not(feature = "developer-tools"))]
async fn try_run_hatch(_cmd_args: &clap::ArgMatches) -> Option<bool> {
    None
}

fn cargo_ai_home_initialization_notice(
    home_was_preexisting: bool,
    home_exists_now: bool,
    home: &Path,
) -> Option<String> {
    if home_was_preexisting || !home_exists_now {
        return None;
    }

    Some(format!(
        "ℹ️ Initialized Cargo AI Home at {}. Set CARGO_AI_HOME to override this location.",
        home.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::{cargo_ai_home_initialization_notice, should_run_automatic_update_check};
    use std::path::Path;

    #[test]
    fn prints_notice_when_home_is_created_during_startup() {
        let notice =
            cargo_ai_home_initialization_notice(false, true, Path::new("/tmp/cargo-ai-home"));

        assert_eq!(
            notice,
            Some(
                "ℹ️ Initialized Cargo AI Home at /tmp/cargo-ai-home. Set CARGO_AI_HOME to override this location."
                    .to_string()
            )
        );
    }

    #[test]
    fn skips_notice_when_home_already_existed() {
        let notice =
            cargo_ai_home_initialization_notice(true, true, Path::new("/tmp/cargo-ai-home"));

        assert_eq!(notice, None);
    }

    #[test]
    fn skips_notice_when_home_still_does_not_exist() {
        let notice =
            cargo_ai_home_initialization_notice(false, false, Path::new("/tmp/cargo-ai-home"));

        assert_eq!(notice, None);
    }

    #[test]
    fn automatic_update_check_requires_a_healthy_persistence_gate() {
        assert!(should_run_automatic_update_check(true, true));
        assert!(!should_run_automatic_update_check(false, true));
        assert!(!should_run_automatic_update_check(true, false));
    }
}
