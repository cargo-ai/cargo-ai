//! CLI parser definition for `cargo ai run`.
use crate::providers::thinking::ThinkingSetting;
use clap::{Arg, ArgAction, ArgGroup, Command};

pub(crate) const MAX_TEXT_VALUE_BYTES: usize = 4096;

fn valid_text_value(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_TEXT_VALUE_BYTES
        && !value.chars().any(char::is_control)
}

fn parse_text_thinking(raw: &str) -> Result<ThinkingSetting, String> {
    let value =
        match raw {
            "default" => return Ok(ThinkingSetting::ProviderDefault),
            "on" => return Ok(ThinkingSetting::On),
            "off" => return Ok(ThinkingSetting::Off),
            _ => match raw.strip_prefix("choice:") {
                Some(v) if matches!(v, "default" | "on" | "off") || v.starts_with("choice:") => v,
                Some(_) => return Err(
                    "Use choice: only to escape default, on, off or a name beginning with choice:"
                        .into(),
                ),
                None => raw,
            },
        };
    if !valid_text_value(value) {
        return Err(
            "Supply a nonblank Thinking level of at most 4096 bytes without control characters."
                .into(),
        );
    }
    Ok(ThinkingSetting::Choice {
        value: value.to_owned(),
    })
}

pub(crate) fn validate_text_model(args: &clap::ArgMatches) -> Result<(), clap::Error> {
    if args.contains_id("text_thinking")
        && !args
            .get_one::<String>("model")
            .is_some_and(|id| valid_text_value(id))
    {
        return Err(clap::Error::raw(clap::error::ErrorKind::ValueValidation,
            "--text-thinking requires a nonblank --model of at most 4096 bytes without control characters.\n"));
    }
    Ok(())
}

/// Builds the `run` command schema.
pub fn command() -> Command {
    super::runtime_common::runtime_command("run", "Run an agent JSON definition without hatching")
        .arg(
            Arg::new("text_thinking")
                .long("text-thinking")
                .value_name("VALUE")
                .requires("model")
                .conflicts_with_all(["thinking", "thinking_choice", "thinking_provider_default", "action", "role_session", "native_role_child"])
                .value_parser(parse_text_thinking)
                .help("Set Thinking for this direct text request only. Send an exact level or use default to omit it. Requires --model")
                .long_help("Set Thinking for the root text request only. Requires --model. Use default to ignore a saved level or supply the exact level to attempt without a catalog lookup or fallback. Lowercase on/off select Ollama switches. Prefix a literal reserved name or a name starting with choice: with choice:. Other requests keep their own settings."),
        )
        .group(
            ArgGroup::new("run_definition_source")
                .args(["name", "config", "json", "stdin", "action"])
                .required(true),
        )
        .arg(
            Arg::new("action")
                .long("action")
                .value_name("ID")
                .help("Run an explicitly declared client action with a validated request")
                .requires_all(["interface", "action_target", "action_request_stdin"])
                .conflicts_with_all(["run_var", "input_override", "input_mode", "input_text", "input_url", "input_image", "input_file", "server", "url", "token"]),
        )
        .arg(Arg::new("role_session").long("role-session").action(ArgAction::SetTrue).requires("action").help("Use the persistent native role session protocol on stdin and NDJSON stdout"))
        .arg(Arg::new("native_role_child").long("native-role-child").action(ArgAction::SetTrue).hide(true).conflicts_with_all(["stdin","action"]))
        .arg(Arg::new("interface").long("interface").value_name("ID").requires("action"))
        .arg(Arg::new("project").long("project").value_name("DIRECTORY").requires("action"))
        .arg(Arg::new("package").long("package").value_name("ALIAS").requires("action"))
        .group(ArgGroup::new("action_target").args(["project", "package"]))
        .arg(Arg::new("action_request_stdin").long("action-request-stdin").action(ArgAction::SetTrue).requires("action").help("Read the declared action request from stdin; distinct from --stdin definition input"))
        .arg(
            Arg::new("name")
                .help("Agent name or local .json config path (shorthand)")
                .conflicts_with_all(["config", "json", "stdin"]),
        )
        .arg(
            Arg::new("from_account")
                .long("from-account")
                .help("Run NAME from your authenticated account instead of local resolution")
                .requires("name")
                .conflicts_with("owner_handle")
                .conflicts_with_all(["config", "json", "stdin"])
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("owner_handle")
                .long("owner-handle")
                .help("Run NAME from this public owner handle instead of local resolution")
                .value_name("HANDLE")
                .requires("name")
                .conflicts_with("from_account")
                .conflicts_with_all(["config", "json", "stdin"])
                .num_args(1),
        )
        .arg(
            Arg::new("definition_path")
                .long("definition-path")
                .help("Account-side definition namespace path to read from (defaults to '/'; not a local filesystem path)")
                .value_name("PATH")
                .requires("name")
                .conflicts_with_all(["config", "json", "stdin"])
                .num_args(1),
        )
        .arg(
            Arg::new("config")
                .long("config")
                .short('c')
                .help("Path to agent definition JSON file")
                .value_name("FILE")
                .conflicts_with_all(["name", "json", "stdin"])
                .num_args(1),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .help("Agent definition JSON (raw JSON string)")
                .value_name("JSON")
                .conflicts_with_all(["name", "config", "stdin"])
                .num_args(1),
        )
        .arg(
            Arg::new("stdin")
                .long("stdin")
                .help("Read agent definition JSON from stdin")
                .conflicts_with_all(["name", "config", "json"])
                .action(ArgAction::SetTrue),
        )
        .after_help(
            "Definition sources:\n  - NAME or PATH: registry name or local .json shorthand\n  - --from-account: account agent NAME from your authenticated account\n  - --owner-handle <HANDLE>: public account agent NAME from another owner\n  - --config <FILE>: agent definition JSON file\n  - --json <JSON>: raw agent definition JSON string\n  - --stdin: read agent definition JSON from stdin",
        )
}

#[cfg(test)]
mod tests {
    use super::{parse_text_thinking, ThinkingSetting};

    #[test]
    fn direct_text_decodes_only_reserved_names_and_one_escape() {
        for (raw, expected) in [
            ("default", ThinkingSetting::ProviderDefault),
            ("on", ThinkingSetting::On),
            ("off", ThinkingSetting::Off),
        ] {
            assert_eq!(parse_text_thinking(raw).unwrap(), expected);
        }
        for (raw, value) in [
            ("On", "On"),
            ("HIGH", "HIGH"),
            ("choice:on", "on"),
            ("choice:off", "off"),
            ("choice:default", "default"),
            ("choice:choice:high", "choice:high"),
        ] {
            assert_eq!(
                parse_text_thinking(raw).unwrap(),
                ThinkingSetting::Choice {
                    value: value.into()
                }
            );
        }
        for raw in [
            "",
            "  ",
            "x\n",
            "a\u{85}",
            "choice:",
            "choice:high",
            "choice:On",
        ] {
            assert!(parse_text_thinking(raw).is_err(), "{raw:?}");
        }
        let limit = format!("choice:choice:a{}", "é".repeat(2044));
        assert!(parse_text_thinking(&limit).is_ok());
        assert!(parse_text_thinking(&(limit + "a")).is_err());
    }

    #[test]
    fn direct_text_requires_one_valid_model_and_exclusive_selector() {
        let parse = |model: &str| {
            crate::args::parse_cli(
                "cargo-ai",
                [
                    "cargo-ai",
                    "run",
                    "agent.json",
                    "--text-thinking=-special",
                    "--model",
                    model,
                ]
                .into_iter()
                .map(Into::into)
                .collect(),
            )
        };
        assert!(parse(&"é".repeat(2048)).is_ok());
        for id in [" ", "x\t", &"x".repeat(4097)] {
            assert!(parse(id).is_err());
        }
        let base = ["run", "agent.json", "--text-thinking", "high"];
        assert!(super::command().try_get_matches_from(base).is_err());
        for flags in [
            vec!["--thinking", "high"],
            vec!["--thinking-choice", "high"],
            vec!["--thinking-provider-default"],
            vec!["--native-role-child"],
            vec!["--text-thinking", "default"],
        ] {
            assert!(super::command()
                .try_get_matches_from(base.into_iter().chain(["--model", "fixture"]).chain(flags))
                .is_err());
        }
    }

    #[test]
    fn action_selection_is_distinct_from_definition_and_business_override_flags() {
        let base = [
            "run",
            "--action",
            "draw",
            "--interface",
            "board",
            "--project",
            ".",
            "--action-request-stdin",
        ];
        assert!(super::command().try_get_matches_from(base).is_ok());
        for extra in [
            vec!["--json", "{}"],
            vec!["--stdin"],
            vec!["--run-var", "panel=x"],
            vec!["--input-override", "panel=x"],
            vec!["--server", "openai"],
            vec!["--url", "https://example.invalid"],
            vec!["--model", "fixture", "--text-thinking", "high"],
        ] {
            assert!(super::command()
                .try_get_matches_from(base.into_iter().chain(extra))
                .is_err());
        }
        assert!(super::command()
            .try_get_matches_from(["run", "--action", "draw", "--action-request-stdin"])
            .is_err());
        assert!(super::command()
            .try_get_matches_from(["run", "--config", "agent.json", "--project", "."])
            .is_err());
        assert!(super::command()
            .try_get_matches_from(base.into_iter().chain(["--package", "demo"]))
            .is_err());
    }

    #[test]
    fn help_describes_definition_source_flags() {
        let mut command = super::command();
        let mut help = Vec::new();
        command
            .write_long_help(&mut help)
            .expect("run help should render");
        let help = String::from_utf8(help).expect("help should be utf8");

        assert!(help.contains("--config <FILE>"));
        assert!(help.contains("--json <JSON>"));
        assert!(help.contains("--stdin"));
        assert!(help.contains("[name]"));
        assert!(help.contains("Agent name or local .json config path (shorthand)"));
        assert!(help.contains("Run an agent JSON definition without hatching"));
        assert!(help.contains("Definition sources:"));
    }
}
