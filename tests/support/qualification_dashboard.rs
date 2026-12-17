//! Combine actual workflow jobs, probe records and the candidate's package catalog.

use super::qualification_catalog::{repository, Catalog};
use super::qualification_policy::{self as policy, Identity, Record, Result, Status, PROVIDERS};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}
#[derive(Deserialize)]
struct Job {
    name: String,
    head_sha: String,
    run_attempt: u64,
    status: String,
    conclusion: Option<String>,
    completed_at: Option<String>,
    html_url: Option<String>,
}
#[derive(Deserialize)]
struct Need {
    result: String,
    outputs: BTreeMap<String, String>,
}

pub struct Inputs {
    pub env: BTreeMap<String, String>,
    pub jobs: String,
    pub catalog: String,
}
impl Inputs {
    fn get(&self, key: &str) -> &str {
        self.env.get(key).map(String::as_str).unwrap_or("")
    }
}

struct Evidence {
    status: Status,
    completed: String,
    links: String,
    attempt: u64,
    absent: bool,
}
impl Evidence {
    fn missing(url: &str, attempt: u64) -> Self {
        Self {
            status: Status::Missing,
            completed: "—".into(),
            links: format!("[Workflow run]({url})"),
            attempt,
            absent: false,
        }
    }
}

fn aggregate(
    jobs: &[Job],
    suffixes: &[(&str, String)],
    trigger: &str,
    attempt: u64,
    url: &str,
) -> Evidence {
    let mut selected = Vec::new();
    for (label, suffix) in suffixes {
        let matches: Vec<_> = jobs
            .iter()
            .filter(|job| {
                job.name.ends_with(suffix)
                    && job.head_sha == trigger
                    && (1..=attempt).contains(&job.run_attempt)
            })
            .collect();
        let Some(latest) = matches.iter().map(|j| j.run_attempt).max() else {
            let mut missing = Evidence::missing(url, attempt);
            missing.absent = !jobs.iter().any(|job| job.name.ends_with(suffix));
            return missing;
        };
        let latest: Vec<_> = matches
            .into_iter()
            .filter(|j| j.run_attempt == latest)
            .collect();
        if latest.len() != 1 || latest[0].status != "completed" {
            return Evidence::missing(url, attempt);
        }
        selected.push((*label, latest[0]));
    }
    let conclusions: Vec<_> = selected
        .iter()
        .map(|(_, j)| match j.conclusion.as_deref() {
            Some("success") => Status::Pass,
            Some("cancelled") => Status::Cancelled,
            Some("skipped") => Status::Skipped,
            Some(
                "action_required" | "failure" | "neutral" | "stale" | "startup_failure"
                | "timed_out",
            ) => Status::Fail,
            _ => Status::Missing,
        })
        .collect();
    let status = [
        Status::Missing,
        Status::Fail,
        Status::Cancelled,
        Status::Skipped,
    ]
    .into_iter()
    .find(|status| conclusions.contains(status))
    .unwrap_or(Status::Pass);
    let prefix = format!("{url}/job/");
    Evidence {
        status,
        completed: selected
            .iter()
            .filter_map(|(_, j)| j.completed_at.as_deref())
            .filter(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b"T:.-+Z".contains(&b))
            })
            .max()
            .unwrap_or("—")
            .into(),
        links: selected
            .iter()
            .map(|(label, job)| {
                let link = job
                    .html_url
                    .as_deref()
                    .filter(|v| {
                        v.strip_prefix(&prefix)
                            .is_some_and(|id| policy::positive(id).is_ok())
                    })
                    .unwrap_or(url);
                format!("[{label}]({link})")
            })
            .collect::<Vec<_>>()
            .join(" · "),
        attempt: selected
            .iter()
            .map(|(_, j)| j.run_attempt)
            .max()
            .unwrap_or(attempt),
        absent: false,
    }
}

fn cell(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "\\|")
        .replace('\r', " ")
        .replace('\n', "<br>")
}
fn row(lines: &mut Vec<String>, values: &[&str]) {
    lines.push(format!(
        "| {} |",
        values
            .iter()
            .map(|v| cell(v))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
}

pub const BLOCKED: &str = "> ❌ **BLOCKED** — at least one required result failed, was cancelled, skipped, or is missing.";

pub fn render(input: &Inputs) -> Result<(String, bool)> {
    let repo = input.get("GITHUB_REPOSITORY");
    let candidate = input.get("CARGO_AI_SHA");
    let trigger = input.get("TRUSTED_TRIGGER_SHA");
    let run_id = input.get("GITHUB_RUN_ID");
    let attempt = policy::positive(input.get("GITHUB_RUN_ATTEMPT"))?;
    policy::positive(run_id)?;
    policy::positive(input.get("GITHUB_RUN_NUMBER"))?;
    if !repository(repo) || !policy::hexadecimal(candidate, 40) || !policy::hexadecimal(trigger, 40)
    {
        return Err("invalid qualification identity");
    }
    let url = format!("https://github.com/{repo}/actions/runs/{run_id}");
    let parsed_jobs = serde_json::from_str::<Jobs>(&input.jobs);
    let jobs_ok = input.get("JOBS_API_STATUS") == "0" && parsed_jobs.is_ok();
    let jobs = parsed_jobs.map(|p| p.jobs).unwrap_or_default();
    let family = |name: &str| {
        aggregate(
            &jobs,
            &[
                ("Ubuntu", format!("{name} (ubuntu-latest)")),
                ("macOS", format!("{name} (macos-latest)")),
                ("Windows", format!("{name} (windows-latest)")),
            ],
            trigger,
            attempt,
            &url,
        )
    };
    let native_stages = [
        "Deterministic tests",
        "Generated provider parity",
        "Installation qualification",
    ];
    let native_jobs: Vec<_> = native_stages
        .iter()
        .flat_map(|stage| {
            ["ubuntu-latest", "macos-latest", "windows-latest"]
                .map(|os| (*stage, format!("{stage} ({os})")))
        })
        .collect();
    let deterministic = aggregate(&jobs, &native_jobs, trigger, attempt, &url);
    let mut security = aggregate(
        &jobs,
        &[("Security audit", "Security audit".into())],
        trigger,
        attempt,
        &url,
    );
    if security.status == Status::Pass {
        security.status = match input.get("SECURITY_RESULT") {
            "success" => Status::Pass,
            "failure" => Status::Fail,
            "cancelled" => Status::Cancelled,
            "skipped" => Status::Skipped,
            _ => Status::Missing,
        };
    }
    let mut package = family("Source package qualification");
    let catalog = Catalog::parse(&input.catalog);
    let canary = catalog.as_ref().ok().and_then(|c| c.canary().ok());
    let catalog_ok = input.get("CATALOG_CHECKOUT_OUTCOME") == "success" && canary.is_some();
    let canary_scope = if catalog_ok {
        let c = canary.unwrap();
        format!(
            "[{}@{}](https://github.com/{}/tree/{}); {} platforms",
            c.repository,
            &c.revision[..12],
            c.repository,
            c.revision,
            c.platforms.len()
        )
    } else {
        package.status = Status::Missing;
        "Qualification catalog unavailable or invalid".into()
    };
    let count = catalog
        .as_ref()
        .ok()
        .filter(|_| catalog_ok)
        .map(|c| c.official_package_count);
    let mut official = family("Official package qualification");
    let official_row = catalog
        .as_ref()
        .ok()
        .filter(|_| catalog_ok)
        .and_then(|c| c.official().ok());
    let official_ok = match count {
        Some(0) => {
            official.status = Status::Skipped;
            matches!(
                input.get("OFFICIAL_PACKAGE_RESULT"),
                "" | "skipped" | "success"
            )
        }
        Some(1) => {
            official_row.is_some()
                && official.status == Status::Pass
                && input.get("OFFICIAL_PACKAGE_RESULT") == "success"
        }
        _ => false,
    };
    let official_scope = match (count, official_row) {
        (Some(0), _) => "No registered official packages".into(),
        (Some(1), Some(row)) => format!(
            "[{}@{}](https://github.com/{}/tree/{}); 3 platforms",
            row.repository,
            &row.revision[..12],
            row.repository,
            row.revision
        ),
        _ => {
            official.status = Status::Missing;
            "Official catalog unavailable or unsupported".into()
        }
    };
    let needs = serde_json::from_str::<BTreeMap<String, Need>>(input.get("PROVIDER_PROBE_RECORDS"));
    let mut providers_ok = needs.is_ok();
    let needs = needs.unwrap_or_default();
    let mut seen = HashSet::new();
    let mut providers = Vec::new();
    let mut excluded = Vec::new();
    let mut limited = Vec::new();
    for provider in PROVIDERS {
        let label = policy::label(provider);
        let mut evidence = aggregate(
            &jobs,
            &[(label, format!("Live {label} conformance"))],
            trigger,
            attempt,
            &url,
        );
        let enrollment = input.get(&format!("LIVE_{}_ENABLED", provider.to_uppercase()));
        let need = needs.get(&format!("live_{provider}"));
        let result = (|| {
            let need = need.ok_or("missing provider dependency")?;
            let raw = need
                .outputs
                .get("evidence")
                .map(String::as_str)
                .unwrap_or("");
            if !policy::required(provider)
                && matches!(enrollment, "" | "false")
                && evidence.absent
                && need.result == "skipped"
            {
                evidence.status = Status::Skipped;
            }
            if evidence.status.job_result() != need.result {
                return Err("job and dependency disagree");
            }
            let mut original_attempt = evidence.attempt;
            if !raw.is_empty() {
                let record = Record::parse(raw.as_bytes())?;
                original_attempt = policy::positive(&record.run_attempt)?;
                if original_attempt > evidence.attempt || !seen.insert(record.probe_id) {
                    return Err("future or duplicate probe identity");
                }
                // GitHub carries successful dependencies forward with the new job
                // attempt while retaining their original, trusted step outputs.
                evidence
                    .links
                    .push_str(&format!(" · evidence attempt {original_attempt}"));
                if !record.attempts.is_empty() {
                    evidence
                        .links
                        .push_str(&format!(" · {} probe attempt(s)", record.attempts.len()));
                    if record.outcome == policy::Outcome::Pass && record.attempts.len() > 1 {
                        evidence.links.push_str(" · passed after retry");
                    }
                }
                if let Some(journey) = &record.journey {
                    evidence.links.push_str(&format!(
                        " · model {} → {} · {}/8 cases, {} request(s) started",
                        cell(&journey.requested_model),
                        cell(&journey.returned_models.join(", ")),
                        journey.completed_cases,
                        journey.requests_started,
                    ));
                }
            }
            policy::evaluate(
                provider,
                raw.as_bytes(),
                &Identity {
                    candidate,
                    run_id,
                    run_attempt: &original_attempt.to_string(),
                    probe_id: None,
                },
                &need.result,
                enrollment,
            )
        })();
        match result {
            Ok(decision) => {
                evidence.status = decision.status;
                providers_ok &= decision.accepted;
                // Only a validated skip can be reported as an intentional exclusion.
                if decision.status == Status::NotConfigured && enrollment == "false" {
                    excluded.push(label);
                    continue;
                }
                if decision.status == Status::Unverified {
                    limited.push(label);
                }
            }
            Err(_) => {
                if !matches!(evidence.status, Status::Fail | Status::Cancelled) {
                    evidence.status = Status::Missing;
                }
                providers_ok = false;
            }
        }
        providers.push((provider, evidence));
    }
    let qualified = jobs_ok
        && catalog_ok
        && official_ok
        && providers_ok
        && security.status == Status::Pass
        && deterministic.status == Status::Pass
        && package.status == Status::Pass
        && input.get("DETERMINISTIC_RESULT") == "success"
        && input.get("PACKAGE_RESULT") == "success";
    let generated = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| "could not format qualification time")?;
    let mut lines = vec![
        "## Cargo AI Product Qualification".into(),
        "".into(),
        if !qualified {
            BLOCKED.into()
        } else if !limited.is_empty() {
            "> ⚠️ **Product Qualification: Passed with warnings**".into()
        } else {
            "> ✅ **Product Qualification: Passed**".into()
        },
        "".into(),
    ];
    if !excluded.is_empty() {
        lines.push(format!(
            "**Test coverage** · Live testing excludes {}",
            excluded.join(", ")
        ));
        lines.push(String::new());
    }
    if !limited.is_empty() {
        lines.push(format!(
            "⚠️ Rate limits prevented live verification for {}",
            limited.join(", ")
        ));
        lines.push(String::new());
    }
    lines.extend([
        format!("- Candidate: [`{candidate}`](https://github.com/{repo}/commit/{candidate})"),
        format!(
            "- Workflow run: [#{} (attempt {attempt})]({url})",
            input.get("GITHUB_RUN_NUMBER")
        ),
        format!("- Generated: `{generated}`"),
        "".into(),
        "| Direction | Check | Policy | Status | Scope | Completed (UTC) | Evidence |".into(),
        "| --- | --- | --- | --- | --- | --- | --- |".into(),
    ]);
    for (check, scope) in [
        (
            "CLI and workflow conformance",
            "Ubuntu, macOS, Windows; shared deterministic family",
        ),
        (
            "Deterministic provider adapters",
            "6 adapters on Ubuntu, macOS, Windows",
        ),
        (
            "Maintained content",
            "Checked-in examples and definitions on the deterministic family",
        ),
    ] {
        row(
            &mut lines,
            &[
                "Product",
                check,
                "required",
                deterministic.status.label(),
                scope,
                &deterministic.completed,
                &deterministic.links,
            ],
        );
    }
    row(
        &mut lines,
        &[
            "Security",
            "Dependency advisory audit",
            "required",
            security.status.label(),
            "Candidate lockfile against the advisory database",
            &security.completed,
            &security.links,
        ],
    );
    row(
        &mut lines,
        &[
            "Package",
            "Public qualification canary lifecycle",
            "required",
            package.status.label(),
            &canary_scope,
            &package.completed,
            &package.links,
        ],
    );
    row(
        &mut lines,
        &[
            "Package",
            "Registered official packages",
            "conditional",
            official.status.label(),
            &official_scope,
            &official.completed,
            &official.links,
        ],
    );
    for (provider, evidence) in providers.iter().filter(|(p, _)| policy::required(p)) {
        row(
            &mut lines,
            &[
                "Live provider",
                policy::label(provider),
                "required",
                evidence.status.label(),
                "Protected representative hosted check",
                &evidence.completed,
                &evidence.links,
            ],
        );
    }
    let mut supplemental = providers
        .iter()
        .filter(|(p, _)| !policy::required(p))
        .peekable();
    if supplemental.peek().is_some() {
        lines.extend(
            [
                "",
                "<details>",
                "<summary>Supplemental provider details</summary>",
                "",
                "| Provider | Result | Evidence |",
                "| --- | --- | --- |",
            ]
            .map(str::to_string),
        );
        for (provider, evidence) in supplemental {
            row(
                &mut lines,
                &[
                    policy::label(provider),
                    evidence.status.label(),
                    &evidence.links,
                ],
            );
        }
        lines.extend([String::new(), "</details>".into()]);
    }
    lines.extend(["", "JUnit and provenance artifacts remain the durable evidence. This summary contains no provider credentials or raw provider responses.", ""].map(str::to_string));
    Ok((lines.join("\n"), qualified))
}
