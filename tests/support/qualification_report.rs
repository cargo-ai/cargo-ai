//! A completed isolated probe reports evidence; policy decides qualification.

use super::qualification_policy::Diagnostic;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Event {
    event_type: String,
    root_run_id: String,
    usage_log_format_version: Option<String>,
    agent_run_id: Option<String>,
    parent_agent_run_id: Option<String>,
    depth: Option<u32>,
    status: Option<String>,
    provider: Option<Provider>,
    error: Option<UsageError>,
    #[serde(default)]
    finish_reason: serde_json::Value,
    #[serde(default)]
    usage: serde_json::Value,
}

#[derive(Deserialize)]
struct Provider {
    server: String,
    profile: String,
    model: String,
    auth_mode: String,
}

#[derive(Deserialize)]
struct UsageError {
    kind: String,
    http_status: Option<u16>,
}

pub(super) struct Context {
    pub path: PathBuf,
    pub candidate: String,
    pub run_id: String,
    pub run_attempt: String,
    pub probe_id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProbeDetails {
    None,
    MistralHttpStatus(Option<u16>),
    GeminiUsage {
        finish_reason: Option<&'static str>,
        output_tokens: Option<u32>,
        thought_tokens: Option<u32>,
    },
}

fn probe_details(request: &Event, provider: &str, diagnostic: Diagnostic) -> ProbeDetails {
    match (provider, diagnostic) {
        ("mistral", Diagnostic::Unknown) => ProbeDetails::MistralHttpStatus(
            request
                .error
                .as_ref()
                .and_then(|error| error.http_status)
                .filter(|status| (100..=599).contains(status)),
        ),
        ("gemini", Diagnostic::ExecutionFailure) => {
            let finish_reason = match request.finish_reason.as_str() {
                Some("completed") => Some("completed"),
                Some("incomplete") => Some("incomplete"),
                Some("failed") => Some("failed"),
                Some("cancelled") => Some("cancelled"),
                Some("STOP") => Some("STOP"),
                Some("MAX_TOKENS") => Some("MAX_TOKENS"),
                Some("SAFETY") => Some("SAFETY"),
                Some("RECITATION") => Some("RECITATION"),
                Some("OTHER") => Some("OTHER"),
                _ => None,
            };
            let count = |value: &serde_json::Value| {
                value
                    .as_u64()
                    .filter(|count| *count <= 1_000_000)
                    .map(|count| count as u32)
            };
            ProbeDetails::GeminiUsage {
                finish_reason,
                output_tokens: count(&request.usage["output_tokens"]),
                thought_tokens: count(
                    &request.usage["output_token_details"]["total_thought_tokens"],
                ),
            }
        }
        _ => ProbeDetails::None,
    }
}

fn hexadecimal(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('0') && value.bytes().all(|b| b.is_ascii_digit())
}

impl Context {
    pub fn from_environment() -> Result<Option<Self>, &'static str> {
        let path = std::env::var_os("CARGO_AI_QUALIFICATION_REPORT");
        let probe = std::env::var_os("CARGO_AI_QUALIFICATION_PROBE");
        if path.is_none() && probe.is_none() {
            return Ok(None);
        }
        let value = |name| std::env::var(name).map_err(|_| "missing qualification identity");
        let context = Self {
            path: path.ok_or("missing qualification destination")?.into(),
            candidate: value("CARGO_AI_SHA")?,
            run_id: value("GITHUB_RUN_ID")?,
            run_attempt: value("GITHUB_RUN_ATTEMPT")?,
            probe_id: value("CARGO_AI_QUALIFICATION_PROBE")?,
        };
        context.validate()?;
        Ok(Some(context))
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !self.path.is_absolute()
            || !hexadecimal(&self.candidate, 40)
            || !hexadecimal(&self.probe_id, 32)
            || !decimal(&self.run_id)
            || !decimal(&self.run_attempt)
        {
            return Err("invalid qualification identity");
        }
        Ok(())
    }

    pub fn write_journey(
        &self,
        journey: super::qualification_policy::Journey,
        outcome: super::qualification_policy::Outcome,
        diagnostic: Diagnostic,
        token: &str,
    ) -> Result<(), &'static str> {
        self.validate()?;
        if token.is_empty()
            || journey.requested_model.contains(token)
            || journey
                .returned_models
                .iter()
                .any(|model| model.contains(token))
        {
            return Err("invalid journey redaction");
        }
        let record = super::qualification_policy::Record {
            schema_version: 1,
            candidate: self.candidate.clone(),
            provider: "typesafe".into(),
            run_id: self.run_id.clone(),
            run_attempt: self.run_attempt.clone(),
            probe_id: self.probe_id.clone(),
            outcome,
            diagnostic,
            attempts: Vec::new(),
            journey: Some(journey),
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| "invalid journey encoding")?;
        if String::from_utf8_lossy(&bytes).contains(token) {
            return Err("invalid journey redaction");
        }
        super::qualification_policy::Record::parse(&bytes)?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(&bytes))
            .map_err(|_| "cannot write journey evidence")
    }

    pub fn write(
        &self,
        provider: &str,
        model: &str,
        profile: &str,
        token: &str,
        exit: Option<i32>,
        usage: &Path,
    ) -> Result<&'static str, &'static str> {
        self.write_with_details(provider, model, profile, token, exit, usage)
            .map(|(outcome, _)| outcome)
    }

    pub fn write_with_details(
        &self,
        provider: &str,
        model: &str,
        profile: &str,
        token: &str,
        exit: Option<i32>,
        usage: &Path,
    ) -> Result<(&'static str, ProbeDetails), &'static str> {
        self.validate()?;
        if !["openai", "anthropic", "gemini", "xai", "mistral"].contains(&provider) {
            return Err("invalid qualification provider");
        }
        let metadata = fs::symlink_metadata(usage).map_err(|_| "missing isolated usage")?;
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            return Err("invalid isolated usage");
        }
        let raw = fs::read_to_string(usage).map_err(|_| "invalid isolated usage")?;
        if token.is_empty() || raw.contains(token) {
            return Err("invalid usage redaction");
        }
        let events = parse_events(&raw)?;
        let outcome = classify_events(&events, provider, model, profile, exit)?;
        let diagnostic = diagnostic(&events[2], outcome);
        let details = probe_details(&events[2], provider, diagnostic);
        let bytes = serde_json::to_vec(&json!({
            "schema_version": 1, "candidate": self.candidate, "provider": provider,
            "run_id": self.run_id, "run_attempt": self.run_attempt,
            "probe_id": self.probe_id, "outcome": outcome,
            "diagnostic": diagnostic,
        }))
        .map_err(|_| "qualification serialization failed")?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
            .map_err(|_| "qualification destination must be new")?;
        file.write_all(&bytes)
            .map_err(|_| "qualification write failed")?;
        Ok((outcome, details))
    }
}

pub(super) fn classify(
    raw: &str,
    provider: &str,
    model: &str,
    profile: &str,
    exit: Option<i32>,
) -> Result<&'static str, &'static str> {
    classify_events(&parse_events(raw)?, provider, model, profile, exit)
}

fn parse_events(raw: &str) -> Result<Vec<Event>, &'static str> {
    raw.lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .map_err(|_| "malformed usage evidence")
}

fn classify_events(
    events: &[Event],
    provider: &str,
    model: &str,
    profile: &str,
    exit: Option<i32>,
) -> Result<&'static str, &'static str> {
    let expected = [
        "usage_log_started",
        "agent_run_started",
        "provider_request_completed",
        "agent_run_completed",
        "root_run_completed",
    ];
    if events.len() != expected.len()
        || events
            .iter()
            .zip(expected)
            .any(|(event, kind)| event.event_type != kind)
    {
        return Err("incomplete or duplicate probe events");
    }
    let root = &events[0].root_run_id;
    let agent = events[1]
        .agent_run_id
        .as_deref()
        .ok_or("missing agent identity")?;
    if root.is_empty()
        || agent.is_empty()
        || events[0].usage_log_format_version.as_deref() != Some("2026-06-10.r1")
        || events.iter().any(|e| &e.root_run_id != root)
        || events[1..4].iter().any(|e| {
            e.agent_run_id.as_deref() != Some(agent)
                || e.parent_agent_run_id.is_some()
                || e.depth != Some(0)
        })
    {
        return Err("uncorrelated probe events");
    }
    let request = &events[2];
    let identity = request
        .provider
        .as_ref()
        .ok_or("missing provider identity")?;
    if identity.server != provider
        || identity.profile != profile
        || identity.model != model
        || identity.auth_mode != "api_key"
    {
        return Err("unexpected provider identity");
    }
    let terminal = match exit {
        Some(0) => "success",
        Some(1) => "failed",
        _ => return Err("probe did not exit normally"),
    };
    if events[3..]
        .iter()
        .any(|e| e.status.as_deref() != Some(terminal))
    {
        return Err("inconsistent terminal evidence");
    }
    match request.status.as_deref() {
        Some("success") if request.error.is_none() => Ok(if terminal == "success" {
            "pass"
        } else {
            "failure"
        }),
        Some("failed") if terminal == "failed" => {
            let error = request
                .error
                .as_ref()
                .ok_or("missing failed request classification")?;
            Ok(if error.kind == "ratelimited" {
                "rate_limited"
            } else {
                "failure"
            })
        }
        _ => Err("inconsistent request evidence"),
    }
}

fn diagnostic(request: &Event, outcome: &str) -> Diagnostic {
    if outcome == "pass" {
        return Diagnostic::None;
    }
    let Some(error) = &request.error else {
        return Diagnostic::ExecutionFailure;
    };
    match error.kind.as_str() {
        "ratelimited" => Diagnostic::RateLimited,
        "connectivity" => Diagnostic::Connectivity,
        "timeout" => Diagnostic::Timeout,
        "unauthorized" => Diagnostic::Unauthorized,
        "modelnotfound" => Diagnostic::ModelNotFound,
        "invalidrequest" => Diagnostic::InvalidRequest,
        "invalidresponse" => Diagnostic::InvalidResponse,
        _ if error.http_status.is_some_and(|s| (500..600).contains(&s)) => Diagnostic::ServerError,
        _ => Diagnostic::Unknown,
    }
}
