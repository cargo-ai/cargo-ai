//! Stable application-facing queries over immutable usage facts.
use crate::usage_store::{self, db_error};
use clap::ArgMatches;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
mod selection;
mod v2;

pub(crate) fn run(matches: &ArgMatches) -> bool {
    match execute(matches) {
        Ok(value) => {
            if let Some(value) = value {
                println!("{}", serde_json::to_string_pretty(&value).unwrap());
            }
            true
        }
        Err(error) => {
            let version = matches
                .subcommand()
                .and_then(|(command, args)| {
                    matches!(command, "runs" | "show" | "summary" | "export")
                        .then(|| args.get_one::<String>("schema-version").map(String::as_str))
                        .flatten()
                })
                .unwrap_or("1");
            println!(
                "{}",
                json!({"schema_version":if version == "2" {2} else {1},"error":{"kind":"usage_operation_failed","message":error}})
            );
            false
        }
    }
}
/// Adapts the existing usage payload without changing its released schemas.
pub(crate) fn machine_run(matches: &ArgMatches) -> Result<Value, super::machine::Failure> {
    let Some((command, args)) = matches.subcommand() else {
        return Err(super::machine::Failure::new(
            "input.invalid",
            "A usage command is required.",
        ));
    };
    if !matches!(
        command,
        "context" | "summary" | "runs" | "show" | "settings"
    ) {
        return Err(super::machine::Failure::new(
            "contract.unsupported",
            "This usage command has no selected finite contract.",
        ));
    }
    let mutation = command == "settings" && args.get_one::<String>("tracking").is_some();
    let value = execute(matches).map_err(|error| {
        let code = if error.contains("cursor") || error.contains("filter") || error.contains("schema") || error.contains("timestamps") {
            "input.invalid"
        } else if mutation { "persistence.failed" } else { "usage.read_failed" };
        super::machine::Failure::new(code, "The usage operation could not be completed.")
            .with_data(json!({"effects":{"local":if mutation {"unknown"} else {"unapplied"},"remote":"unapplied"}}))
    })?.ok_or_else(|| super::machine::Failure::new("contract.incomplete", "The usage operation returned no payload."))?;
    if mutation {
        let requested = args.get_one::<String>("tracking").unwrap() == "on";
        let saved = usage_store::settings().map_err(|_| {
            super::machine::Failure::new(
                "persistence.unverified",
                "The saved usage setting could not be verified.",
            )
        })?;
        if saved.tracking != requested {
            return Err(super::machine::Failure::new(
                "persistence.unverified",
                "The saved usage setting differs from the requested value.",
            ));
        }
    }
    Ok(
        json!({"usage":value,"effects":{"local":if mutation {"applied"} else {"unapplied"},"remote":"unapplied"},"postconditions_verified":mutation}),
    )
}

fn envelope() -> Value {
    json!({"schema_version":1,"coverage":{"capture_incomplete":usage_store::incomplete(),"completion":"committed_events_only","unobservable_loss":"process termination or an unwritable home can leave unrecorded facts"}})
}
fn validate_time(value: &str) -> Result<(), String> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| "Usage time filters require RFC3339 UTC timestamps".to_string())
        .and_then(|timestamp| {
            if timestamp.offset() == time::UtcOffset::UTC {
                Ok(())
            } else {
                Err("Usage time filters require UTC timestamps".into())
            }
        })
}
fn execute(matches: &ArgMatches) -> Result<Option<Value>, String> {
    let (command, args) = matches
        .subcommand()
        .ok_or("A usage subcommand is required")?;
    if command == "settings" {
        let mut settings = usage_store::settings()?;
        if let Some(value) = args.get_one::<String>("tracking") {
            settings.tracking = value == "on";
            crate::config::settings::mutate_usage_tracking(settings.tracking)?;
        }
        let mut output = envelope();
        output["settings"] = serde_json::to_value(settings).unwrap();
        output["effective_tracking"] = json!(usage_store::tracking_enabled()?);
        return Ok(Some(output));
    }
    if command == "context" {
        let mut value = serde_json::to_value(crate::usage_attribution::inspect_context())
            .map_err(|_| "Cannot encode usage context")?;
        value["schema_version"] = json!(1);
        return Ok(Some(value));
    }
    let version = if matches!(command, "runs" | "show" | "summary" | "export") {
        args.get_one::<String>("schema-version")
            .map(String::as_str)
            .unwrap_or("1")
    } else {
        "1"
    };
    if version == "2" {
        return v2::execute(command, args);
    }
    if matches!(command, "runs" | "show" | "summary" | "export") {
        v2::reject_v1_options(command, args)?;
    }
    let db = usage_store::open_database(command == "delete" && args.get_flag("confirm"))?;
    if command == "delete" {
        let before = args.get_one::<String>("before");
        if let Some(before) = before {
            validate_time(before)?;
        }
        let mut count = 0;
        if let Some(mut db) = db {
            let transaction = db
                .transaction_with_behavior(if args.get_flag("confirm") {
                    rusqlite::TransactionBehavior::Immediate
                } else {
                    rusqlite::TransactionBehavior::Deferred
                })
                .map_err(db_error)?;
            count=transaction.query_row("SELECT COUNT(*) FROM usage_events WHERE (?1 IS NULL OR julianday(created_at)<julianday(?1))",[before],|row|row.get::<_,i64>(0)).map_err(db_error)?;
            if args.get_flag("confirm") {
                transaction.execute("DELETE FROM usage_events WHERE (?1 IS NULL OR julianday(created_at)<julianday(?1))",[before]).map_err(db_error)?;
                transaction.commit().map_err(db_error)?;
            }
        }
        let mut output = envelope();
        output["selected_records"] = json!(count);
        output["deleted"] = json!(args.get_flag("confirm"));
        output["scope"]=json!("local history and queued selections only; remote copies remain; already transmitted uploads may complete");
        return Ok(Some(output));
    }
    for flag in ["after", "before"] {
        if let Some(value) = args.get_one::<String>(flag) {
            validate_time(value)?;
        }
    }
    let mut snapshot = 0i64;
    let mut after_sequence = 0i64;
    if let Some(db) = db.as_ref() {
        snapshot = db
            .query_row(
                "SELECT COALESCE(MAX(sequence),0) FROM usage_events",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)?;
    }
    if command != "summary" {
        if let Some(cursor) = args.get_one::<String>("cursor") {
            let (high, after) = cursor.split_once(':').ok_or("Invalid usage cursor")?;
            snapshot = high.parse().map_err(|_| "Invalid usage cursor")?;
            after_sequence = after.parse().map_err(|_| "Invalid usage cursor")?;
            if snapshot < 0 || after_sequence < 0 || after_sequence > snapshot {
                return Err("Invalid usage cursor".into());
            }
        }
    }
    let mut output = envelope();
    output["snapshot"] = json!(snapshot.to_string());
    if matches!(command, "show" | "export") {
        let limit = *args.get_one::<u32>("limit").unwrap() as usize;
        let run = if command == "show" {
            args.get_one::<String>("run-id").map(String::as_str)
        } else {
            None
        };
        let mut events = if let Some(db) = db.as_ref() {
            selection::event_page(db, snapshot, after_sequence, run, args, limit)?
        } else {
            Vec::new()
        };
        let more = events.len() > limit;
        events.truncate(limit);
        output["next_cursor"] = if more {
            json!(format!("{}:{}", snapshot, events.last().unwrap().0))
        } else {
            Value::Null
        };
        output["coverage"]["capture_incomplete"] =
            json!(usage_store::incomplete() || events.iter().any(|(_, event)| incomplete(event)));
        if command == "export" {
            for (_, event) in events {
                println!("{}", event);
            }
            if more {
                eprintln!("Next cursor: {}", output["next_cursor"].as_str().unwrap());
            }
            return Ok(None);
        }
        output["events"] = json!(events
            .into_iter()
            .map(|(_, event)| event)
            .collect::<Vec<_>>());
        return Ok(Some(output));
    }
    let limit = if command == "runs" {
        Some(*args.get_one::<u32>("limit").unwrap() as usize)
    } else {
        None
    };
    let mut roots = if let Some(db) = db.as_ref() {
        selection::root_page(db, snapshot, after_sequence, args, limit)?
    } else {
        Vec::new()
    };
    let more = limit.is_some_and(|limit| roots.len() > limit);
    if let Some(limit) = limit {
        roots.truncate(limit);
    }
    let mut histories = Vec::with_capacity(roots.len());
    for (sequence, root) in roots {
        let records = selection::root_records(db.as_ref().unwrap(), snapshot, &root, args)?;
        histories.push((sequence, root, records));
    }
    let context: Vec<_> = histories
        .iter()
        .flat_map(|(_, _, records)| records.iter().map(|record| &record.event))
        .collect();
    let selected: Vec<_> = histories
        .iter()
        .flat_map(|(_, _, records)| {
            records
                .iter()
                .filter(|record| record.selected)
                .map(|record| &record.event)
        })
        .collect();
    output["coverage"]["capture_incomplete"] =
        json!(usage_store::incomplete() || context.iter().any(|event| incomplete(event)));
    output["coverage"]["lifecycle_scope"] = json!("selected_roots_at_snapshot");
    output["coverage"]["usage_scope"] =
        json!("matching_request_completions_and_unfinished_starts_in_interval");
    if command == "summary" {
        output["summary"] = summarize_with_context(&selected, &context)?;
        let mut groups: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
        for event in selected_requests(&selected, &context) {
            let day = event["timestamp"]
                .as_str()
                .unwrap_or("")
                .get(..10)
                .unwrap_or("");
            let key = json!([
                day,
                event["provider"]["profile"],
                event["provider"]["server"],
                event["provider"]["requested_model"],
                event["provider"]["resolved_model"]
            ])
            .to_string();
            groups.entry(key).or_default().push(event);
        }
        let mut summaries = Vec::with_capacity(groups.len());
        for (key, events) in groups {
            let roots: BTreeSet<_> = events
                .iter()
                .filter_map(|event| event["root_run_id"].as_str())
                .collect();
            let lifecycle: Vec<_> = context
                .iter()
                .copied()
                .filter(|event| roots.contains(event["root_run_id"].as_str().unwrap_or("")))
                .collect();
            summaries.push(json!({"key":serde_json::from_str::<Value>(&key).unwrap(),"summary":summarize_with_context(&events,&lifecycle)?}));
        }
        output["groups"] = json!(summaries);
        return Ok(Some(output));
    }
    let mut runs = Vec::with_capacity(histories.len());
    for (_, root, records) in &histories {
        let context: Vec<_> = records.iter().map(|record| &record.event).collect();
        let facts: Vec<_> = records
            .iter()
            .filter(|record| record.selected)
            .map(|record| &record.event)
            .collect();
        let agent_run_ids: BTreeSet<_> = context
            .iter()
            .filter_map(|event| event["agent_run_id"].as_str())
            .collect();
        let status = context
            .iter()
            .find(|event| event["event_type"] == "root_run_completed")
            .map(|event| event["status"].clone())
            .unwrap_or(json!("interrupted_or_running"));
        runs.push(json!({"root_run_id":root,"agent_run_ids":agent_run_ids,"summary":summarize_with_context(&facts,&context)?,"status":status}));
    }
    output["next_cursor"] = if more {
        json!(format!("{}:{}", snapshot, histories.last().unwrap().0))
    } else {
        Value::Null
    };
    output["runs"] = json!(runs);
    Ok(Some(output))
}

fn incomplete(event: &Value) -> bool {
    event["capture_incomplete"] == true || event["capture_coverage"] == "incomplete"
}

fn attempt_key(event: &Value) -> Option<(&str, &str)> {
    Some((
        event["root_run_id"].as_str().unwrap_or(""),
        event["attempt_id"]
            .as_str()
            .or_else(|| event["operation_id"].as_str())?,
    ))
}

fn selected_requests<'a>(events: &[&'a Value], context: &[&Value]) -> Vec<&'a Value> {
    let completed: BTreeSet<_> = context
        .iter()
        .filter(|event| event["event_type"] == "provider_request_completed")
        .filter_map(|event| attempt_key(event))
        .collect();
    let mut started = BTreeSet::new();
    events
        .iter()
        .copied()
        .filter(|event| {
            if event["event_type"] == "provider_request_completed" {
                return true;
            }
            if event["event_type"] != "provider_request_started" {
                return false;
            }
            attempt_key(event).is_none_or(|key| !completed.contains(&key) && started.insert(key))
        })
        .collect()
}

#[cfg(test)]
fn summarize(events: &[&Value]) -> Result<Value, String> {
    summarize_with_context(events, events)
}

fn summarize_with_context(events: &[&Value], context: &[&Value]) -> Result<Value, String> {
    let requests = selected_requests(events, context);
    let mut tokens = serde_json::Map::new();
    let mut unknown = serde_json::Map::new();
    for field in ["input_tokens", "output_tokens", "total_tokens"] {
        let mut sum = 0u64;
        let mut missing = 0;
        for event in &requests {
            if let Some(value) = event["usage"][field]
                .as_u64()
                .filter(|_| event["event_type"] == "provider_request_completed")
            {
                sum = sum
                    .checked_add(value)
                    .ok_or("Usage aggregate overflow; inspect individual exact integer facts")?;
            } else {
                missing += 1;
            }
        }
        tokens.insert(field.into(), json!(sum));
        unknown.insert(field.into(), json!(missing));
    }
    let count = |kind: &str| {
        context
            .iter()
            .filter(|event| event["event_type"] == kind)
            .count()
    };
    let roots: BTreeSet<_> = context
        .iter()
        .filter_map(|event| event["root_run_id"].as_str())
        .collect();
    let agents: BTreeSet<_> = context
        .iter()
        .filter_map(|event| event["agent_run_id"].as_str())
        .collect();
    let completed: BTreeSet<_> = context
        .iter()
        .filter(|event| event["event_type"] == "root_run_completed")
        .filter_map(|event| event["root_run_id"].as_str())
        .collect();
    let failures = requests
        .iter()
        .filter(|event| event["status"] == "failed")
        .count();
    let percentiles = |kind: &str| {
        let source = if kind == "provider_request_completed" {
            events
        } else {
            context
        };
        let mut durations: Vec<_> = source
            .iter()
            .filter(|event| event["event_type"] == kind)
            .filter_map(|event| event["duration_ms"].as_u64())
            .collect();
        durations.sort_unstable();
        let percentile = |p: usize| {
            if durations.is_empty() {
                Value::Null
            } else {
                json!(durations[(durations.len() * p).div_ceil(100).saturating_sub(1)])
            }
        };
        json!({"count":durations.len(),"p50_ms":percentile(50),"p95_ms":percentile(95)})
    };
    let completed_agents: BTreeSet<_> = context
        .iter()
        .filter(|event| event["event_type"] == "agent_run_completed")
        .filter_map(|event| event["agent_run_id"].as_str())
        .collect();
    let started_tools: BTreeSet<_> = context
        .iter()
        .filter(|event| event["event_type"] == "tool_run_started")
        .filter_map(|event| event["operation_id"].as_str())
        .collect();
    let completed_tools: BTreeSet<_> = context
        .iter()
        .filter(|event| event["event_type"] == "tool_run_completed")
        .filter_map(|event| event["operation_id"].as_str())
        .collect();
    Ok(json!({
        "tokens": tokens, "unknown_request_counts": unknown,
        "capture_incomplete": context.iter().any(|event| incomplete(event)),
        "capture_incomplete_event_count": context.iter().filter(|event| incomplete(event)).count(),
        "request_count": requests.len(), "unfinished_request_count":requests.iter().filter(|event|event["event_type"]=="provider_request_started").count(), "root_run_count": roots.len(), "agent_run_count": agents.len(),
        "tool_count": count("tool_run_started"), "tool_completed_count": count("tool_run_completed"),
        "incomplete_run_count": roots.difference(&completed).count(),
        "incomplete_agent_run_count": agents.difference(&completed_agents).count(),
        "incomplete_tool_count": started_tools.difference(&completed_tools).count(),
        "error_count": failures, "error_rate": {"numerator": failures, "denominator": requests.len()},
        "retry_rate": {
            "numerator": requests.iter().filter(|event| event["attempt_index"].as_u64().unwrap_or(1) > 1).count(),
            "denominator": requests.len(),
        },
        "latency": {"provider": percentiles("provider_request_completed"),
            "run_wall_clock": percentiles("root_run_completed"), "tool": percentiles("tool_run_completed")},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aggregates_known_tokens_without_parent_double_count_or_unknown_zero() {
        let a = json!({"event_type":"provider_request_completed","root_run_id":"root","agent_run_id":"child","status":"success","usage":{"input_tokens":4,"output_tokens":0},"duration_ms":10});
        let b = json!({"event_type":"provider_request_completed","root_run_id":"root","agent_run_id":"parent","status":"failed","usage":null,"duration_ms":20});
        let c = json!({"event_type":"root_run_completed","root_run_id":"root","duration_ms":25,"usage":{"input_tokens":999}});
        let result = summarize(&[&a, &b, &c]).unwrap();
        assert_eq!(result["tokens"]["input_tokens"], 4);
        assert_eq!(result["unknown_request_counts"]["input_tokens"], 1);
        assert_eq!(result["tokens"]["output_tokens"], 0);
        assert_eq!(result["unknown_request_counts"]["output_tokens"], 1);
        assert_eq!(result["root_run_count"], 1);
        assert_eq!(result["latency"]["run_wall_clock"]["p95_ms"], 25);
    }
    #[test]
    fn restored_incomplete_coverage_survives_aggregation() {
        let event = json!({"event_type":"provider_request_completed","root_run_id":"restored-root","usage":{"input_tokens":8},"capture_incomplete":true,"restored":true});
        let summary = summarize(&[&event]).unwrap();
        assert_eq!(summary["tokens"]["input_tokens"], 8);
        assert_eq!(summary["capture_incomplete"], true);
        assert_eq!(summary["capture_incomplete_event_count"], 1);
    }

    #[test]
    fn aggregate_overflow_is_explicit() {
        let a =
            json!({"event_type":"provider_request_completed","usage":{"input_tokens":u64::MAX}});
        let b = json!({"event_type":"provider_request_completed","usage":{"input_tokens":1}});
        assert!(summarize(&[&a, &b]).is_err());
    }
    #[test]
    fn unfinished_attempts_are_unknown_and_start_completion_pairs_count_once() {
        let start = json!({"event_type":"provider_request_started","root_run_id":"root","attempt_id":"done","status":"started"});
        let completed = json!({"event_type":"provider_request_completed","root_run_id":"root","attempt_id":"done","usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10},"duration_ms":12});
        let unfinished = json!({"event_type":"provider_request_started","root_run_id":"root","attempt_id":"unfinished","status":"started"});
        let summary = summarize(&[&start, &completed, &unfinished]).unwrap();
        assert_eq!(summary["request_count"], 2);
        assert_eq!(summary["unfinished_request_count"], 1);
        assert_eq!(summary["unknown_request_counts"]["input_tokens"], 1);
        assert_eq!(summary["tokens"]["input_tokens"], 7);
        assert_eq!(summary["latency"]["provider"]["count"], 1);
        let before_completion = summarize_with_context(&[&start], &[&start, &completed]).unwrap();
        assert_eq!(before_completion["request_count"], 0);
        assert_eq!(before_completion["unfinished_request_count"], 0);
        assert_eq!(before_completion["tokens"]["input_tokens"], 0);
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    use std::path::PathBuf;
    struct Home {
        path: PathBuf,
        old: Option<std::ffi::OsString>,
        tracking: Option<std::ffi::OsString>,
    }
    impl Home {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("usage-contract-{}", uuid::Uuid::now_v7()));
            let old = std::env::var_os("CARGO_AI_HOME");
            let tracking = std::env::var_os("CARGO_AI_USAGE_TRACKING");
            unsafe {
                std::env::set_var("CARGO_AI_HOME", &path);
                std::env::remove_var("CARGO_AI_USAGE_TRACKING");
            }
            Self {
                path,
                old,
                tracking,
            }
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            unsafe {
                if let Some(old) = &self.old {
                    std::env::set_var("CARGO_AI_HOME", old);
                } else {
                    std::env::remove_var("CARGO_AI_HOME");
                }
                if let Some(old) = &self.tracking {
                    std::env::set_var("CARGO_AI_USAGE_TRACKING", old);
                } else {
                    std::env::remove_var("CARGO_AI_USAGE_TRACKING");
                }
            }
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
    fn query(args: &[&str]) -> Value {
        let matches = crate::args::parse_cli(
            "cargo-ai",
            ["cargo-ai", "usage"]
                .iter()
                .copied()
                .chain(args.iter().copied())
                .map(std::ffi::OsString::from)
                .collect(),
        )
        .unwrap();
        execute(matches.subcommand_matches("usage").unwrap())
            .unwrap()
            .unwrap()
    }
    fn record(id: &str, root: &str, value: u64) {
        let db = usage_store::open_database(true).unwrap().unwrap();
        usage_store::insert_event(&db,&json!({"schema_version":1,"event_id":id,"root_run_id":root,"agent_run_id":root,"event_type":"provider_request_completed","timestamp":"2026-09-22T00:00:00Z","provider":{"server":"typesafe","requested_model":"jev","resolved_model":"jev-1"},"status":"success","usage":{"input_tokens":value,"output_tokens":0,"total_tokens":value}})).unwrap();
    }
    #[test]
    fn v2_passive_queries_preserve_populated_v1_store() {
        let _home = Home::new();
        let directory = usage_store::directory();
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.sqlite3");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE usage_events(sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT UNIQUE NOT NULL, root_run_id TEXT, agent_run_id TEXT,
                event_type TEXT NOT NULL, created_at TEXT NOT NULL, record_json TEXT NOT NULL);
             CREATE TABLE usage_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version=1;",
        )
        .unwrap();
        let event = json!({
            "schema_version": 1,
            "event_id": "legacy-event",
            "root_run_id": "legacy-root",
            "agent_run_id": "legacy-root",
            "event_type": "root_run_completed",
            "timestamp": "2026-09-22T00:00:00Z",
            "status": "success"
        });
        db.execute(
            "INSERT INTO usage_events(event_id,root_run_id,agent_run_id,event_type,created_at,record_json)
             VALUES('legacy-event','legacy-root','legacy-root','root_run_completed','2026-09-22T00:00:00Z',?1)",
            [event.to_string()],
        )
        .unwrap();
        drop(db);
        let original = std::fs::read(&path).unwrap();

        let summary = query(&["summary", "--json", "--schema-version", "2"]);
        assert_eq!(summary["summary"]["root_run_count"], 1);
        let runs = query(&["runs", "--json", "--schema-version", "2"]);
        assert_eq!(runs["runs"][0]["root_run_id"], "legacy-root");
        let show = query(&["show", "legacy-root", "--json", "--schema-version", "2"]);
        assert_eq!(show["events"][0], event);
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn machine_contract_usage_preserves_v1_v2_domain_payloads_and_tracking_independence() {
        let _home = Home::new();
        record("fixture-event", "fixture-root", 7);
        for words in [
            vec!["summary", "--json"],
            vec!["summary", "--json", "--schema-version", "2"],
            vec!["runs", "--json"],
            vec!["runs", "--json", "--schema-version", "2"],
            vec!["show", "fixture-root", "--json"],
            vec!["show", "fixture-root", "--json", "--schema-version", "2"],
            vec!["context", "--json"],
            vec!["settings", "--json"],
        ] {
            let args = crate::args::parse_cli(
                "cargo-ai",
                ["cargo-ai", "usage"]
                    .into_iter()
                    .chain(words.iter().copied())
                    .map(Into::into)
                    .collect(),
            )
            .unwrap();
            let args = args.subcommand_matches("usage").unwrap();
            let legacy = execute(args).unwrap().unwrap();
            let selected = machine_run(args).unwrap();
            assert_eq!(selected["usage"], legacy);
            assert_eq!(selected["effects"]["local"], "unapplied");
        }
        let args = crate::args::parse_cli(
            "cargo-ai",
            ["cargo-ai", "usage", "settings", "--tracking", "off"]
                .into_iter()
                .map(Into::into)
                .collect(),
        )
        .unwrap();
        let selected = machine_run(args.subcommand_matches("usage").unwrap()).unwrap();
        assert_eq!(selected["effects"]["local"], "applied");
        assert_eq!(selected["postconditions_verified"], true);
        let saved = usage_store::settings().unwrap();
        assert!(!saved.tracking);
        assert!(!saved.backup_enabled);
        assert_eq!(
            query(&["summary", "--json"])["summary"]["tokens"]["input_tokens"],
            7
        );
    }

    #[test]
    fn empty_reads_and_optout_do_not_create_history() {
        let home = Home::new();
        assert_eq!(query(&["runs", "--json"])["runs"], json!([]));
        assert!(!home.path.exists());
        assert_eq!(query(&["summary", "--json"])["summary"]["request_count"], 0);
        assert!(!home.path.exists());
        query(&["settings", "--tracking", "off", "--json"]);
        assert!(
            crate::usage_log::UsageLogContext::from_runtime(None, 0, None)
                .unwrap()
                .is_none()
        );
        assert!(!home.path.join("usage").exists());
    }
    #[test]
    fn automatic_capture_query_and_settings_preserve_existing_fields() {
        let home = Home::new();
        std::fs::create_dir_all(&home.path).unwrap();
        std::fs::write(
            home.path.join("config.toml"),
            "profile = []\n[future]\nvalue='keep'\n",
        )
        .unwrap();
        let (_, mut guard) = crate::usage_log::UsageLogContext::from_runtime(None, 0, None)
            .unwrap()
            .unwrap();
        guard.finish_success();
        let runs = query(&["runs", "--json"]);
        assert_eq!(runs["runs"].as_array().unwrap().len(), 1);
        assert_eq!(runs["runs"][0]["status"], "success");
        query(&["settings", "--tracking", "off", "--json"]);
        let config = std::fs::read_to_string(home.path.join("config.toml")).unwrap();
        assert!(config.contains("keep"));
        assert_eq!(
            query(&["runs", "--json"])["runs"].as_array().unwrap().len(),
            1
        );
    }
    #[test]
    fn pages_keep_snapshot_and_delete_is_explicit_local_only() {
        let _home = Home::new();
        record("one", "a", 4);
        record("two", "b", 6);
        let first = query(&["runs", "--json", "--limit", "1"]);
        let cursor = first["next_cursor"].as_str().unwrap();
        record("three", "c", 100);
        let second = query(&["runs", "--json", "--limit", "1", "--cursor", cursor]);
        assert_eq!(second["runs"].as_array().unwrap().len(), 1);
        assert_eq!(second["runs"][0]["root_run_id"], "b");
        assert!(second["next_cursor"].is_null());
        assert_eq!(query(&["delete", "--all", "--json"])["selected_records"], 3);
        assert_eq!(
            query(&["summary", "--json"])["summary"]["tokens"]["input_tokens"],
            110
        );
        assert_eq!(
            query(&[
                "delete",
                "--before",
                "2026-09-23T00:00:00Z",
                "--confirm",
                "--json"
            ])["selected_records"],
            3
        );
        assert_eq!(query(&["summary", "--json"])["summary"]["request_count"], 0);
    }
    #[test]
    fn metadata_filters_keep_exact_requested_and_resolved_models() {
        let _home = Home::new();
        record("one", "a", 4);
        assert_eq!(
            query(&["summary", "--json", "--model", "jev"])["summary"]["request_count"],
            1
        );
        assert_eq!(
            query(&["summary", "--json", "--resolved-model", "jev"])["summary"]["request_count"],
            0
        );
        assert_eq!(
            query(&["summary", "--json", "--resolved-model", "jev-1"])["summary"]["request_count"],
            1
        );
    }

    #[test]
    fn first_run_page_preserves_interleaved_totals_order_and_lookahead() {
        let _home = Home::new();
        record("first", "z", 4);
        record("second", "a", 6);
        record("third", "z", 8);
        record("fourth", "c", 10);
        record("last", "a", 12);
        let first = query(&["runs", "--json", "--limit", "2"]);
        assert_eq!(first["next_cursor"], "5:2");
        assert_eq!(first["runs"][0]["root_run_id"], "z");
        assert_eq!(first["runs"][0]["summary"]["tokens"]["input_tokens"], 12);
        assert_eq!(first["runs"][1]["root_run_id"], "a");
        assert_eq!(first["runs"][1]["summary"]["tokens"]["input_tokens"], 18);
        let matching = query(&["runs", "--json", "--limit", "2", "--model", "jev"]);
        assert_eq!(matching["runs"], first["runs"]);
        assert_eq!(matching["next_cursor"], first["next_cursor"]);
        let excluded = query(&["runs", "--json", "--limit", "2", "--model", "other"]);
        assert_eq!(excluded["runs"], json!([]));
        assert!(excluded["next_cursor"].is_null());
        let last = query(&["runs", "--json", "--limit", "2", "--cursor", "5:2"]);
        assert_eq!(last["runs"].as_array().unwrap().len(), 1);
        assert_eq!(last["runs"][0]["root_run_id"], "c");
        assert!(last["next_cursor"].is_null());
    }

    #[test]
    fn late_root_page_does_not_decode_preceding_or_following_roots() {
        let _home = Home::new();
        for index in 0..40 {
            record(&format!("event-{index}"), &format!("root-{index}"), index);
        }
        let first = query(&["runs", "--limit", "1", "--json"]);
        assert_eq!(first["runs"][0]["root_run_id"], "root-0");
        let db = usage_store::open_database(true).unwrap().unwrap();
        db.execute_batch("DROP TRIGGER usage_events_immutable")
            .unwrap();
        db.execute(
            "UPDATE usage_events SET opaque_json='not JSON' WHERE sequence<39 OR sequence=40",
            [],
        )
        .unwrap();
        let page = query(&["runs", "--limit", "1", "--cursor", "40:38", "--json"]);
        assert_eq!(page["runs"].as_array().unwrap().len(), 1);
        assert_eq!(page["runs"][0]["root_run_id"], "root-38");
        assert_eq!(page["next_cursor"], "40:39");
    }

    #[test]
    fn show_and_export_select_cursor_limit_and_filters_before_decoding() {
        let _home = Home::new();
        for index in 0..40 {
            record(&format!("event-{index}"), "root", index);
        }
        let db = usage_store::open_database(true).unwrap().unwrap();
        db.execute_batch("DROP TRIGGER usage_events_immutable")
            .unwrap();
        db.execute(
            "UPDATE usage_events SET opaque_json='not JSON' WHERE sequence<39",
            [],
        )
        .unwrap();
        let shown = query(&[
            "show",
            "root",
            "--cursor",
            "40:38",
            "--limit",
            "1",
            "--provider",
            "typesafe",
            "--json",
        ]);
        assert_eq!(shown["events"].as_array().unwrap().len(), 1);
        assert_eq!(shown["events"][0]["event_id"], "event-38");
        assert_eq!(shown["next_cursor"], "40:39");
        let matches = crate::args::parse_cli(
            "cargo-ai",
            [
                "cargo-ai",
                "usage",
                "export",
                "--cursor",
                "40:38",
                "--limit",
                "1",
                "--provider",
                "typesafe",
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        )
        .unwrap();
        let usage = matches.subcommand_matches("usage").unwrap();
        let args = usage.subcommand_matches("export").unwrap();
        let events = selection::event_page(&db, 40, 38, None, args, 1).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].1["event_id"], "event-38");
        assert!(execute(usage).unwrap().is_none());
    }

    #[test]
    fn interval_usage_keeps_snapshot_lifecycle_without_out_of_window_tokens() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        let insert = |id: &str, kind: &str, timestamp: &str, extra: Value| {
            let mut event = json!({"schema_version":1,"event_id":id,"root_run_id":"root","agent_run_id":"agent","event_type":kind,"timestamp":timestamp,"provider":{"server":"typesafe","requested_model":"jev","resolved_model":"jev-1"}});
            event
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            usage_store::insert_event(&db, &event).unwrap();
        };
        insert(
            "start",
            "agent_run_started",
            "2026-09-21T23:59:50Z",
            json!({}),
        );
        insert(
            "tool-start",
            "tool_run_started",
            "2026-09-21T23:59:51Z",
            json!({"operation_id":"tool-1"}),
        );
        insert(
            "request",
            "provider_request_completed",
            "2026-09-21T23:59:59Z",
            json!({"attempt_id":"request-1","usage":{"input_tokens":7},"duration_ms":5}),
        );
        insert(
            "tool-end",
            "tool_run_completed",
            "2026-09-22T00:00:01Z",
            json!({"operation_id":"tool-1","duration_ms":10000}),
        );
        insert(
            "request-later",
            "provider_request_completed",
            "2026-09-22T00:00:02Z",
            json!({"attempt_id":"request-2","usage":{"input_tokens":1000},"duration_ms":99}),
        );
        insert(
            "agent-end",
            "agent_run_completed",
            "2026-09-22T00:00:03Z",
            json!({"status":"success","duration_ms":13000}),
        );
        insert(
            "root-end",
            "root_run_completed",
            "2026-09-22T00:00:03Z",
            json!({"status":"success","duration_ms":13000}),
        );
        let args = [
            "--after",
            "2026-09-21T23:59:58Z",
            "--before",
            "2026-09-22T00:00:00Z",
            "--provider",
            "typesafe",
            "--json",
        ];
        let runs = query(&[&["runs"][..], &args].concat());
        assert_eq!(runs["runs"][0]["status"], "success");
        let summary = query(&[&["summary"][..], &args].concat());
        for result in [
            &runs["runs"][0]["summary"],
            &summary["summary"],
            &summary["groups"][0]["summary"],
        ] {
            assert_eq!(result["tokens"]["input_tokens"], 7);
            assert_eq!(result["request_count"], 1);
            assert_eq!(result["incomplete_run_count"], 0);
            assert_eq!(result["incomplete_agent_run_count"], 0);
            assert_eq!(result["incomplete_tool_count"], 0);
            assert_eq!(result["latency"]["provider"]["p95_ms"], 5);
            assert_eq!(result["latency"]["run_wall_clock"]["p95_ms"], 13000);
            assert_eq!(result["latency"]["tool"]["p95_ms"], 10000);
        }
        assert_eq!(
            summary["coverage"]["lifecycle_scope"],
            "selected_roots_at_snapshot"
        );
        let historical = query(&[
            "runs",
            "--cursor",
            "3:0",
            "--before",
            "2026-09-22T00:00:00Z",
            "--json",
        ]);
        assert_eq!(historical["runs"][0]["status"], "interrupted_or_running");
    }

    fn attributed_event(
        id: &str,
        environment: &str,
        package_source: &str,
        package: &str,
        input: u64,
    ) -> Value {
        json!({
            "schema_version":1,"event_id":id,"root_run_id":id,"agent_run_id":id,
            "attempt_id":id,"event_type":"provider_request_completed",
            "timestamp":"2026-09-22T00:00:00Z",
            "provider":{"profile":"default","server":"typesafe","requested_model":"jev","resolved_model":"jev-1"},
            "status":"success","usage":{"input_tokens":input,"output_tokens":0,"total_tokens":input},
            "attribution":{"schema_version":1,
                "environment":{"id":environment,"source":"cargo_ai_install_id","unknown_reason":null},
                "package":{"id":package,"source":package_source,"version":"1.0.0","content_digest":"digest","hosted_version_id":null},
                "package_location":{"path":"/packages/p","source":"canonical_package_root","unknown_reason":null},
                "agent":{"id":"agent-1","source":"package_key","key":"main","definition_hash":"revision"},
                "workspace":{"path":"/work/w","source":"canonical_project_root","environment_id":environment,"unknown_reason":null},
                "runtime":{"kind":"cli","version":"0.4.4","build_target":"test","executable_path":null,"executable_sha256":"runtime-digest","generator_version":null}
            }
        })
    }

    fn attributed_record(
        id: &str,
        environment: &str,
        package_source: &str,
        package: &str,
        input: u64,
    ) {
        let db = usage_store::open_database(true).unwrap().unwrap();
        usage_store::insert_event(
            &db,
            &attributed_event(id, environment, package_source, package, input),
        )
        .unwrap();
    }

    #[test]
    fn v2_named_groups_and_structured_filters_preserve_v1_contract() {
        let _home = Home::new();
        attributed_record("one", "environment-a", "authored_project_id", "same", 4);
        attributed_record("two", "environment-b", "hosted_source_id", "same", 6);
        let v1 = query(&["summary", "--json"]);
        assert_eq!(v1["schema_version"], 1);
        assert_eq!(
            v1["groups"][0]["key"],
            json!(["2026-09-22", "default", "typesafe", "jev", "jev-1"])
        );
        let v2 = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package,package_location,agent,workspace",
            "--json",
        ]);
        assert_eq!(v2["schema_version"], 2);
        assert_eq!(v2["summary"]["tokens"]["input_tokens"], 10);
        assert_eq!(v2["groups"].as_array().unwrap().len(), 2);
        assert_eq!(v2["coverage"]["attribution"]["legacy_request_count"], 0);
        assert!(v2["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |group| group["key"]["package"]["source"] == "authored_project_id"
                    && group["key"]["package_location"]["environment_id"] == "environment-a"
            ));
        let filtered = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--package",
            r#"{"source":"hosted_source_id","id":"same"}"#,
            "--json",
        ]);
        assert_eq!(filtered["summary"]["tokens"]["input_tokens"], 6);
        assert_eq!(
            filtered["groups"][0]["key"]["package"]["source"],
            "hosted_source_id"
        );
        let location = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package_location",
            "--package-location",
            r#"{"environment_id":"environment-a","path":"/packages/p"}"#,
            "--json",
        ]);
        assert_eq!(location["summary"]["request_count"], 1);
    }

    #[test]
    fn v2_group_pages_keep_complete_totals_and_reject_deleted_snapshot() {
        let _home = Home::new();
        for index in 0..24 {
            attributed_record(
                &format!("event-{index}"),
                "environment-a",
                "authored_project_id",
                &format!("package-{index}"),
                1,
            );
        }
        let first = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--limit",
            "5",
            "--json",
        ]);
        assert_eq!(first["summary"]["request_count"], 24);
        assert_eq!(first["groups"].as_array().unwrap().len(), 5);
        let cursor = first["next_cursor"].as_str().unwrap();
        attributed_record(
            "later",
            "environment-a",
            "authored_project_id",
            "package-later",
            100,
        );
        let second = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--limit",
            "5",
            "--cursor",
            cursor,
            "--json",
        ]);
        assert_eq!(second["summary"]["request_count"], 24);
        assert_eq!(second["groups"].as_array().unwrap().len(), 5);
        let db = usage_store::open_database(true).unwrap().unwrap();
        db.execute("DELETE FROM usage_events WHERE event_id='event-0'", [])
            .unwrap();
        let matches = crate::args::parse_cli(
            "cargo-ai",
            [
                "cargo-ai",
                "usage",
                "summary",
                "--schema-version",
                "2",
                "--group-by",
                "package",
                "--cursor",
                cursor,
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        )
        .unwrap();
        let error = execute(matches.subcommand_matches("usage").unwrap()).unwrap_err();
        assert!(error.contains("deleted"));
    }

    #[test]
    fn v2_streams_complete_high_cardinality_snapshot_and_exact_u64() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        for index in 0..600 {
            let event = attributed_event(
                &format!("event-{index}"),
                "environment-a",
                "authored_project_id",
                &format!("package-{index}"),
                1,
            );
            usage_store::insert_event(&db, &event).unwrap();
        }
        let first = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--limit",
            "100",
            "--json",
        ]);
        assert_eq!(first["summary"]["request_count"], 600);
        assert_eq!(first["summary"]["tokens"]["input_tokens"], 600);
        assert_eq!(first["groups"].as_array().unwrap().len(), 100);
        assert!(first["next_cursor"].as_str().is_some());
        let second = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--limit",
            "100",
            "--cursor",
            first["next_cursor"].as_str().unwrap(),
            "--json",
        ]);
        assert_eq!(second["summary"]["request_count"], 600);
        assert_eq!(second["groups"].as_array().unwrap().len(), 100);
        assert_ne!(first["groups"][0]["key"], second["groups"][0]["key"]);
    }

    #[test]
    fn v2_mixed_legacy_future_and_unknown_attempts_are_honest() {
        let _home = Home::new();
        record("legacy", "legacy", 4);
        let db = usage_store::open_database(true).unwrap().unwrap();
        let mut future = attributed_event(
            "future",
            "environment-a",
            "authored_project_id",
            "future",
            5,
        );
        future["attribution"]["schema_version"] = json!(9);
        usage_store::insert_event(&db, &future).unwrap();
        let mut start = attributed_event(
            "start",
            "environment-a",
            "authored_project_id",
            "current",
            0,
        );
        start["event_type"] = json!("provider_request_started");
        start["usage"] = Value::Null;
        usage_store::insert_event(&db, &start).unwrap();
        let v2 = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--json",
        ]);
        assert_eq!(v2["summary"]["request_count"], 3);
        assert_eq!(v2["summary"]["unfinished_request_count"], 1);
        assert_eq!(v2["summary"]["unknown_request_counts"]["input_tokens"], 1);
        assert_eq!(v2["coverage"]["attribution"]["legacy_request_count"], 1);
        assert_eq!(
            v2["coverage"]["attribution"]["unsupported_schema_request_count"],
            1
        );
        assert_eq!(
            v2["coverage"]["attribution"]["dimensions"]["package"]["unknown_request_count"],
            2
        );
    }

    #[test]
    fn v2_exact_u64_overflow_is_an_error() {
        let _home = Home::new();
        attributed_record(
            "max",
            "environment-a",
            "authored_project_id",
            "package",
            u64::MAX,
        );
        let exact = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--json",
        ]);
        assert_eq!(exact["summary"]["tokens"]["input_tokens"], json!(u64::MAX));
        attributed_record(
            "one-more",
            "environment-a",
            "authored_project_id",
            "package",
            1,
        );
        let matches = crate::args::parse_cli(
            "cargo-ai",
            ["cargo-ai", "usage", "summary", "--schema-version", "2"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
        )
        .unwrap();
        let error = execute(matches.subcommand_matches("usage").unwrap()).unwrap_err();
        assert!(error.contains("overflow"));
    }

    #[test]
    fn v2_out_of_interval_completion_prevents_false_unfinished_attempt() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        let mut start = attributed_event(
            "start",
            "environment-a",
            "authored_project_id",
            "package",
            0,
        );
        start["root_run_id"] = json!("root");
        start["attempt_id"] = json!("attempt");
        start["event_type"] = json!("provider_request_started");
        start["usage"] = Value::Null;
        usage_store::insert_event(&db, &start).unwrap();
        let mut complete = attributed_event(
            "complete",
            "environment-a",
            "authored_project_id",
            "package",
            7,
        );
        complete["root_run_id"] = json!("root");
        complete["attempt_id"] = json!("attempt");
        complete["timestamp"] = json!("2026-09-23T00:00:00Z");
        usage_store::insert_event(&db, &complete).unwrap();
        let interval = query(&[
            "summary",
            "--schema-version",
            "2",
            "--before",
            "2026-09-23T00:00:00Z",
            "--group-by",
            "package",
            "--json",
        ]);
        assert_eq!(interval["summary"]["request_count"], 0);
        assert_eq!(interval["summary"]["unfinished_request_count"], 0);
        let full = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "package",
            "--json",
        ]);
        assert_eq!(full["summary"]["request_count"], 1);
        assert_eq!(full["summary"]["tokens"]["input_tokens"], 7);
    }
    #[test]
    fn v2_known_attribution_filters_safely_exclude_undecodable_unrelated_rows() {
        let _home = Home::new();
        attributed_record(
            "known",
            "environment-a",
            "authored_project_id",
            "package",
            5,
        );
        record("broken", "unrelated", 9);
        let db = usage_store::open_database(true).unwrap().unwrap();
        db.execute_batch("DROP TRIGGER usage_events_immutable")
            .unwrap();
        db.execute(
            "UPDATE usage_events SET opaque_json='not JSON' WHERE event_id='broken'",
            [],
        )
        .unwrap();
        for indexed in [true, false] {
            if !indexed {
                db.execute_batch("DROP INDEX usage_events_attribution_environment; DROP INDEX usage_events_attribution_package; DROP INDEX usage_events_attribution_location; DROP INDEX usage_events_attribution_agent; DROP INDEX usage_events_attribution_workspace;").unwrap();
            }
            let selected = query(&[
                "summary",
                "--schema-version",
                "2",
                "--environment",
                "environment-a",
                "--json",
            ]);
            assert_eq!(selected["summary"]["request_count"], 1);
            assert_eq!(selected["summary"]["tokens"]["input_tokens"], 5);
        }
        let matches = crate::args::parse_cli(
            "cargo-ai",
            ["cargo-ai", "usage", "summary", "--schema-version", "2"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
        )
        .unwrap();
        let error = execute(matches.subcommand_matches("usage").unwrap()).unwrap_err();
        assert!(error.contains("malformed JSON"), "{error}");
        let raw: String = db
            .query_row(
                "SELECT record_json FROM usage_event_records WHERE event_id='broken'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, "not JSON");
    }
    fn restored_event(id: &str, namespace: u128, location: u128, input: u64) -> Value {
        let uuid = |value| uuid::Uuid::from_u128(value).to_string();
        let known = |value| json!({"state":"known","id":uuid(value)});
        let mut event = attributed_event(
            id,
            "local-home",
            "authored_project_id",
            "local-package",
            input,
        );
        event.as_object_mut().unwrap().remove("attribution");
        event["restored"] = json!(true);
        event["restored_attribution"] = json!({"schema_version":1,"namespace":{"kind":"usage_backup","account_binding":uuid(namespace)},"value":{
            "schema_version":1,"environment":known(10),"package":known(20),
            "package_location":{"state":"known","id":uuid(location),"environment_id":uuid(10)},
            "agent":{"state":"known","id":uuid(30),"identity_scope":"package"},
            "workspace":{"state":"known","id":uuid(location+100),"environment_id":uuid(11)},
            "package_revision":known(40),"agent_revision":known(50),
            "runtime":{"kind":"cli","version":"0.4.4","build_target":"aarch64-apple-darwin","executable":known(60),"build":known(70)}
        }});
        assert!(crate::usage_backup::attribution::validate(
            &event["restored_attribution"]["value"]
        ));
        event
    }

    #[test]
    fn v2_restored_dimensions_preserve_namespaces_and_round_trip_filters() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        for event in [
            restored_event("remote-one", 1, 80, 1),
            restored_event("remote-two", 1, 81, 2),
            restored_event("other-account", 2, 80, 3),
            attributed_event(
                "local",
                "local-home",
                "authored_project_id",
                "local-package",
                4,
            ),
        ] {
            usage_store::insert_event(&db, &event).unwrap();
        }
        record("legacy", "legacy", 5);
        let default = query(&["summary", "--json"]);
        assert_eq!(default["summary"]["tokens"]["input_tokens"], 15);
        for (dimension, flag) in [
            ("environment", "--environment"),
            ("package", "--package"),
            ("package_location", "--package-location"),
            ("agent", "--agent"),
            ("workspace", "--workspace"),
            ("runtime_version", "--runtime-version"),
            ("package_revision", "--package-revision"),
            ("agent_revision", "--agent-revision"),
            ("runtime_digest", "--runtime-digest"),
        ] {
            let result = query(&[
                "summary",
                "--schema-version",
                "2",
                "--group-by",
                dimension,
                "--json",
            ]);
            assert_eq!(result["summary"]["tokens"]["input_tokens"], 15);
            assert_eq!(result["coverage"]["attribution"]["legacy_request_count"], 1);
            assert_eq!(
                result["coverage"]["attribution"]["unsupported_schema_request_count"],
                0
            );
            let remote: Vec<_> = result["groups"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|group| group["key"][dimension]["namespace"]["kind"] == "usage_backup")
                .collect();
            assert_eq!(
                remote.len(),
                if matches!(dimension, "workspace" | "package_location") {
                    3
                } else {
                    2
                },
                "{dimension}"
            );
            for group in remote {
                let key = &group["key"][dimension];
                assert!(key.get("path").is_none());
                let filter = key["filter_value"].as_str().unwrap();
                let selected = query(&[
                    "summary",
                    "--schema-version",
                    "2",
                    "--group-by",
                    dimension,
                    flag,
                    filter,
                    "--json",
                ]);
                assert_eq!(
                    selected["summary"]["request_count"], group["summary"]["request_count"],
                    "{dimension}"
                );
                assert_eq!(
                    selected["summary"]["tokens"], group["summary"]["tokens"],
                    "{dimension}"
                );
                let runs = query(&["runs", "--schema-version", "2", flag, filter, "--json"]);
                assert_eq!(
                    runs["runs"].as_array().unwrap().len() as u64,
                    group["summary"]["request_count"].as_u64().unwrap()
                );
            }
        }
        let local = query(&[
            "summary",
            "--schema-version",
            "2",
            "--package",
            r#"{"source":"authored_project_id","id":"local-package"}"#,
            "--json",
        ]);
        assert_eq!(local["summary"]["request_count"], 1);
        assert_eq!(local["summary"]["tokens"]["input_tokens"], 4);
    }

    #[test]
    fn v2_restored_runtime_digest_groups_builds_independently_of_paths() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        for (id, executable, build, input) in [
            ("first", 60, 70, 1),
            ("moved", 61, 70, 2),
            ("replaced", 60, 71, 4),
        ] {
            let mut event = restored_event(id, 1, 80, input);
            for (key, value) in [("executable", executable), ("build", build)] {
                event["restored_attribution"]["value"]["runtime"][key]["id"] =
                    json!(uuid::Uuid::from_u128(value).to_string());
            }
            usage_store::insert_event(&db, &event).unwrap();
        }
        let result = query(&[
            "summary",
            "--schema-version",
            "2",
            "--group-by",
            "runtime_digest",
            "--json",
        ]);
        let groups = result["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        for group in groups {
            let key = &group["key"]["runtime_digest"];
            let expected = if key["id"] == uuid::Uuid::from_u128(70).to_string() {
                3
            } else {
                4
            };
            assert_eq!(group["summary"]["tokens"]["input_tokens"], expected);
            let selected = query(&[
                "summary",
                "--schema-version",
                "2",
                "--runtime-digest",
                key["filter_value"].as_str().unwrap(),
                "--json",
            ]);
            assert_eq!(selected["summary"]["tokens"]["input_tokens"], expected);
        }
    }

    #[test]
    fn v2_invalid_restored_filter_rejects_without_creating_home() {
        let home = Home::new();
        let filter = json!({"namespace":{"kind":"usage_backup","account_binding":"invalid"},"dimension":"package","state":"known","id":"invalid"}).to_string();
        let matches = crate::args::parse_cli(
            "cargo-ai",
            [
                "cargo-ai",
                "usage",
                "summary",
                "--schema-version",
                "2",
                "--package",
                &filter,
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        )
        .unwrap();
        assert!(execute(matches.subcommand_matches("usage").unwrap())
            .unwrap_err()
            .contains("filter_value"));
        assert!(!home.path.exists());
    }

    #[test]
    fn v2_restored_none_unknown_future_and_filter_validation_are_explicit() {
        let _home = Home::new();
        let db = usage_store::open_database(true).unwrap().unwrap();
        let mut event = restored_event("none", 1, 80, 7);
        event["restored_attribution"]["value"]["workspace"] = json!({"state":"none"});
        event["restored_attribution"]["value"]["package"] =
            json!({"state":"unavailable","reason":"missing_package_identity"});
        event["restored_attribution"]["value"]["agent"]["identity_scope"] =
            json!("package_location");
        event["restored_attribution"]["value"]["package_revision"] =
            json!({"state":"unavailable","reason":"not_reported"});
        assert!(crate::usage_backup::attribution::validate(
            &event["restored_attribution"]["value"]
        ));
        usage_store::insert_event(&db, &event).unwrap();
        let mut future = restored_event("future", 1, 81, 8);
        future["restored_attribution"]["schema_version"] = json!(9);
        usage_store::insert_event(&db, &future).unwrap();
        for (dimension, flag, known) in
            [("workspace", "--workspace", 1), ("package", "--package", 0)]
        {
            let result = query(&[
                "summary",
                "--schema-version",
                "2",
                "--group-by",
                dimension,
                "--json",
            ]);
            assert_eq!(result["coverage"]["attribution"]["legacy_request_count"], 0);
            assert_eq!(
                result["coverage"]["attribution"]["unsupported_schema_request_count"],
                1
            );
            assert_eq!(
                result["coverage"]["attribution"]["dimensions"][dimension]["known_request_count"],
                known
            );
            let group = result["groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["key"][dimension]["filter_value"].is_string())
                .unwrap();
            let filter = group["key"][dimension]["filter_value"].as_str().unwrap();
            assert_eq!(
                query(&["summary", "--schema-version", "2", flag, filter, "--json"])["summary"]
                    ["tokens"]["input_tokens"],
                7
            );
            let mut invalid: Value = serde_json::from_str(filter).unwrap();
            invalid["path"] = json!("/private/path");
            let matches = crate::args::parse_cli(
                "cargo-ai",
                [
                    "cargo-ai",
                    "usage",
                    "summary",
                    "--schema-version",
                    "2",
                    flag,
                    &invalid.to_string(),
                ]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            )
            .unwrap();
            assert!(execute(matches.subcommand_matches("usage").unwrap())
                .unwrap_err()
                .contains("filter_value"));
        }
    }
}
