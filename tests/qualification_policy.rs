//! Offline policy and actual maintainer-entrypoint qualification contracts.

#[path = "support/qualification_policy.rs"]
#[allow(dead_code)]
mod qualification_policy;

use qualification_policy::{evaluate, Identity, Outcome, Record, PROVIDERS};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::OnceLock,
};

fn record(provider: &str, outcome: &str) -> Value {
    let mut value = json!({"schema_version":1,"candidate":"a".repeat(40),"provider":provider,
        "run_id":"123","run_attempt":"2","probe_id":format!("{:032x}", PROVIDERS.iter().position(|p| *p == provider).unwrap() + 1),"outcome":outcome});
    if provider == "typesafe" {
        value["diagnostic"] = json!(if outcome == "rate_limited" {
            "rate_limited"
        } else if outcome == "pass" {
            "none"
        } else {
            "execution_failure"
        });
        value["journey"] = json!({"requested_model":"jev-1.13.0","returned_models":["jev-1.13.0"],"requests_started":8,"completed_cases":if outcome == "pass" {8} else {7}});
    }
    value
}

#[test]
fn typed_records_and_primary_supplemental_contract() {
    let candidate = "a".repeat(40);
    let id = Identity {
        candidate: &candidate,
        run_id: "123",
        run_attempt: "2",
        probe_id: None,
    };
    for provider in PROVIDERS {
        for outcome in ["pass", "rate_limited", "failure"] {
            let raw = record(provider, outcome).to_string();
            let decision = evaluate(provider, raw.as_bytes(), &id, "success", "true").unwrap();
            assert_eq!(
                decision.accepted,
                outcome == "pass"
                    || (outcome == "rate_limited" && !qualification_policy::required(provider))
            );
            for job in ["failure", "cancelled", "skipped", "missing"] {
                assert!(evaluate(provider, raw.as_bytes(), &id, job, "true").is_err());
            }
        }
    }
    for (key, value) in [
        ("schema_version", json!(true)),
        ("schema_version", json!(2)),
        ("candidate", json!("a".repeat(39))),
        ("provider", json!("unknown")),
        ("run_id", json!(123)),
        ("run_attempt", json!("02")),
        ("probe_id", json!("b".repeat(31))),
        ("outcome", json!("unavailable")),
        ("unexpected", json!("secret-marker")),
    ] {
        let mut data = record("mistral", "pass");
        data[key] = value;
        assert!(Record::parse(data.to_string().as_bytes()).is_err(), "{key}");
    }
    let raw = record("mistral", "pass").to_string();
    let duplicate = raw.replacen('{', "{\"provider\":\"mistral\",", 1);
    for value in [
        duplicate,
        "{}".into(),
        "[]".into(),
        " ".repeat(2049),
        "{broken".into(),
    ] {
        assert!(Record::parse(value.as_bytes()).is_err());
    }
    assert!(Record::parse(&[0xff]).is_err());
    for (key, value) in [
        ("candidate", "c".repeat(40)),
        ("run_id", "124".into()),
        ("run_attempt", "1".into()),
        ("provider", "gemini".into()),
    ] {
        let mut data = record("mistral", "pass");
        data[key] = json!(value);
        assert!(evaluate(
            "mistral",
            data.to_string().as_bytes(),
            &id,
            "success",
            "true"
        )
        .is_err());
    }
    let nonce = Identity {
        probe_id: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ..id
    };
    assert!(evaluate("mistral", raw.as_bytes(), &nonce, "success", "true").is_err());
    for flag in ["", "false"] {
        assert!(
            evaluate("mistral", b"", &id, "skipped", flag)
                .unwrap()
                .accepted
        );
        assert!(evaluate("mistral", raw.as_bytes(), &id, "skipped", flag).is_err());
        assert!(evaluate("mistral", b"", &id, "success", flag).is_err());
    }
    assert!(evaluate("mistral", raw.as_bytes(), &id, "success", "TRUE").is_err());
    assert_eq!(
        Record::parse(raw.as_bytes()).unwrap().outcome,
        Outcome::Pass
    );
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("cq-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(gate());
        command
            .arg(mode)
            .current_dir(&self.0)
            .env("CARGO_AI_HOME", self.path("isolated-home"))
            .env("CARGO_AI_DISABLE_KEYCHAIN", "1")
            .env("RUNNER_TEMP", &self.0)
            .env("GITHUB_OUTPUT", self.path("output"))
            .env("GITHUB_STEP_SUMMARY", self.path("summary"));
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gate() -> &'static Path {
    static GATE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    GATE.get_or_init(|| {
        // Build the real example once, in this test's existing Cargo target tree.
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new(env!("CARGO"));
        command.current_dir(env!("CARGO_MANIFEST_DIR")).args([
            "build",
            "--locked",
            "--example",
            "qualification-gate",
            "--message-format=json-render-diagnostics",
        ]);
        for provider in PROVIDERS {
            command.env_remove(format!("{}_API_KEY", provider.to_uppercase()));
        }
        let rustc = Command::new("rustc").arg("-vV").output().unwrap();
        assert!(rustc.status.success());
        let version = String::from_utf8(rustc.stdout).unwrap();
        let host = version
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap();
        // The local wrapper passes --target as an argument, not an environment variable.
        // Match that target tree; native CI without an explicit target keeps its layout.
        let configured_target = std::env::var("CARGO_BUILD_TARGET").ok();
        if let Some(target) = gate_build_target(&exe, host, configured_target.as_deref()) {
            command.args(["--target", target]);
        }
        let output = command
            .output()
            .map_err(|error| format!("cannot build maintainer example: {error}"))?;
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        if !output.status.success() {
            return Err("maintainer example failed to build; no retry in this test run".into());
        }
        gate_artifact(&output.stdout)
    })
    .as_ref()
    .expect("maintainer entrypoint must build")
}

fn gate_build_target<'a>(
    executable: &Path,
    host: &'a str,
    configured: Option<&'a str>,
) -> Option<&'a str> {
    if executable
        .ancestors()
        .skip(1)
        .any(|ancestor| ancestor.file_name().is_some_and(|name| name == host))
    {
        Some(host)
    } else {
        configured
    }
}

fn gate_artifact(output: &[u8]) -> Result<PathBuf, String> {
    let text = std::str::from_utf8(output)
        .map_err(|_| "invalid maintainer example build output".to_owned())?;
    let artifacts: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|artifact| {
            artifact["reason"] == "compiler-artifact"
                && artifact["target"]["name"] == "qualification-gate"
                && artifact["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "example"))
        })
        .collect();
    if artifacts.len() != 1 {
        return Err("expected exactly one compiled maintainer example artifact".into());
    }
    let path = artifacts[0]["executable"]
        .as_str()
        .map(PathBuf::from)
        .ok_or("compiled maintainer example has no executable")?;
    if !path.is_absolute() || !path.is_file() {
        return Err(format!(
            "invalid maintainer example executable: {}",
            path.display()
        ));
    }
    Ok(path)
}

#[test]
fn maintainer_artifact_uses_exact_cargo_output_and_rejects_invalid_selection() {
    let fixture = Fixture::new();
    let executable = fixture.path("reported-output");
    fs::write(&executable, b"artifact selection fixture").unwrap();
    let executable = fs::canonicalize(executable).unwrap();
    let artifact = json!({
        "reason": "compiler-artifact",
        "target": {"name": "qualification-gate", "kind": ["example"]},
        "executable": executable,
    });
    let mut unrelated = artifact.clone();
    unrelated["target"]["name"] = json!("another-example");
    let mut wrong_kind = artifact.clone();
    wrong_kind["target"]["kind"] = json!(["bin"]);
    let output = format!("{unrelated}\n{wrong_kind}\n{artifact}\n");
    assert_eq!(gate_artifact(output.as_bytes()).unwrap(), executable);
    for output in [
        String::new(),
        unrelated.to_string(),
        wrong_kind.to_string(),
        format!("{artifact}\n{artifact}\n"),
    ] {
        assert!(gate_artifact(output.as_bytes()).is_err());
    }
    for path in [
        Value::Null,
        json!("relative-executable"),
        json!(fixture.path("missing-executable")),
        json!(fixture.0),
    ] {
        let mut invalid = artifact.clone();
        invalid["executable"] = path;
        assert!(gate_artifact(invalid.to_string().as_bytes()).is_err());
    }
    assert!(gate_artifact(&[0xff]).is_err());
}

#[test]
fn maintainer_target_preserves_native_override_across_cargo_layouts() {
    let host = "aarch64-apple-darwin";
    let configured = "x86_64-unknown-linux-musl";
    for tail in [
        "debug/deps/qualification_policy-hash",
        "debug/build/cargo-ai/hash/out/qualification_policy-hash",
        "release/build/cargo-ai/hash/out/qualification_policy-hash",
    ] {
        let explicit_native = Path::new("custom-target-tree").join(host).join(tail);
        assert_eq!(gate_build_target(&explicit_native, host, None), Some(host));
        assert_eq!(
            gate_build_target(&explicit_native, host, Some(configured)),
            Some(host)
        );
        let implicit_native = Path::new("custom-target-tree").join(tail);
        assert_eq!(gate_build_target(&implicit_native, host, None), None);
        assert_eq!(
            gate_build_target(&implicit_native, host, Some(configured)),
            Some(configured)
        );
    }
}

fn catalog() -> String {
    // Retain explicit coverage of the historical zero-official-package policy.
    let mut value: toml::Value = toml::from_str(include_str!(
        "../.github/package-qualification-catalog.toml"
    ))
    .unwrap();
    value.as_table_mut().unwrap().remove("official_packages");
    value["official_package_count"] = 0.into();
    toml::to_string(&value).unwrap()
}

struct Dashboard {
    env: BTreeMap<String, String>,
    jobs: Value,
    needs: Value,
    catalog: String,
}
impl Dashboard {
    fn new() -> Self {
        let mut env = BTreeMap::new();
        for (key, value) in [
            ("GITHUB_REPOSITORY", "cargo-ai/cargo-ai"),
            ("GITHUB_RUN_ID", "123"),
            ("GITHUB_RUN_NUMBER", "7"),
            ("GITHUB_RUN_ATTEMPT", "2"),
            ("JOBS_API_STATUS", "0"),
            ("CATALOG_CHECKOUT_OUTCOME", "success"),
            ("DETERMINISTIC_RESULT", "success"),
            ("PACKAGE_RESULT", "success"),
            ("SECURITY_RESULT", "success"),
            ("LIVE_GEMINI_ENABLED", "true"),
            ("LIVE_XAI_ENABLED", "true"),
            ("LIVE_MISTRAL_ENABLED", "true"),
            ("LIVE_TYPESAFE_ENABLED", "true"),
        ] {
            env.insert(key.into(), value.into());
        }
        env.insert("CARGO_AI_SHA".into(), "a".repeat(40));
        env.insert("TRUSTED_TRIGGER_SHA".into(), "c".repeat(40));
        let mut jobs = Vec::new();
        let mut needs = json!({});
        for family in ["Deterministic tests", "Source package qualification"] {
            for os in ["ubuntu-latest", "macos-latest", "windows-latest"] {
                jobs.push(Self::job(&format!("{family} ({os})")));
            }
        }
        for provider in PROVIDERS {
            jobs.push(Self::job(&format!(
                "Live {} conformance",
                qualification_policy::label(provider)
            )));
            needs[format!("live_{provider}")] = json!({"result":"success","outputs":{"evidence":record(provider, "pass").to_string()}});
        }
        jobs.push(Self::job("Security audit"));
        for stage in ["Generated provider parity", "Installation qualification"] {
            for os in ["ubuntu-latest", "macos-latest", "windows-latest"] {
                jobs.push(Self::job(&format!("{stage} ({os})")));
            }
        }
        Self {
            env,
            jobs: json!({"jobs":jobs}),
            needs,
            catalog: catalog(),
        }
    }
    fn job(name: &str) -> Value {
        json!({"name":name,"head_sha":"c".repeat(40),"run_attempt":2,
        "status":"completed","conclusion":"success","completed_at":"2026-09-10T12:00:00Z",
        "html_url":"https://github.com/cargo-ai/cargo-ai/actions/runs/123/job/456"})
    }
    fn outcome(&mut self, provider: &str, outcome: &str) {
        self.needs[format!("live_{provider}")]["outputs"]["evidence"] =
            json!(record(provider, outcome).to_string());
    }
    fn run(&self) -> (Output, String) {
        let fixture = Fixture::new();
        fs::write(fixture.path("jobs.json"), self.jobs.to_string()).unwrap();
        fs::write(fixture.path("catalog.toml"), &self.catalog).unwrap();
        let output = fixture
            .command("aggregate")
            .envs(&self.env)
            .env("JOBS_JSON", fixture.path("jobs.json"))
            .env("CATALOG_PATH", fixture.path("catalog.toml"))
            .env("PROVIDER_PROBE_RECORDS", self.needs.to_string())
            .output()
            .unwrap();
        (output, fs::read_to_string(fixture.path("summary")).unwrap())
    }
}

#[test]
fn coverage_note_requires_an_explicit_and_verified_skip() {
    for mode in ["skipped", "invalid", "unexpected", "stale", "failure"] {
        let mut data = Dashboard::new();
        data.env
            .insert("LIVE_MISTRAL_ENABLED".into(), "false".into());
        let job = data.jobs["jobs"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|job| job["name"] == "Live Mistral conformance")
            .unwrap();
        if mode != "unexpected" {
            job["conclusion"] = json!("skipped");
            data.needs["live_mistral"]["result"] = json!("skipped");
            if mode != "stale" {
                data.needs["live_mistral"]["outputs"] = json!({});
            }
        }
        if mode == "invalid" {
            data.env
                .insert("LIVE_MISTRAL_ENABLED".into(), "FALSE".into());
        }
        if mode == "failure" {
            data.outcome("openai", "failure");
        }
        let (out, summary) = data.run();
        assert_eq!(out.status.success(), mode == "skipped", "{mode}: {summary}");
        assert_eq!(
            summary.contains("Live testing excludes Mistral"),
            matches!(mode, "skipped" | "failure")
        );
        assert_eq!(summary.contains("BLOCKED"), mode != "skipped");
    }
}

#[test]
fn actual_dashboard_requires_complete_correlated_evidence_and_collapses_supplemental_details() {
    let mut happy = Dashboard::new();
    happy.outcome("mistral", "rate_limited");
    let (output, summary) = happy.run();
    assert!(output.status.success());
    let headline = summary
        .find("Product Qualification: Passed with warnings")
        .unwrap();
    assert!(!summary.contains("✅ **Product Qualification: Passed**"));
    assert!(
        summary
            .find("Rate limits prevented live verification for Mistral")
            .unwrap()
            < summary.find("<details>").unwrap()
    );
    let details = summary.find("<details>").unwrap();
    assert!(headline < details && summary.find("not verified").unwrap() > details);
    assert!(summary.contains("✅ pass") && summary.contains("⚠️ not verified — rate limited"));
    for provider in ["openai", "anthropic"] {
        let mut data = Dashboard::new();
        data.outcome(provider, "rate_limited");
        assert!(!data.run().0.status.success());
    }
    for provider in PROVIDERS {
        let mut data = Dashboard::new();
        data.outcome(provider, "failure");
        assert!(!data.run().0.status.success());
    }
    for case in 0..22 {
        let mut data = Dashboard::new();
        data.outcome("mistral", "rate_limited");
        match case {
            0 => data.needs["live_mistral"]["outputs"] = json!({}),
            1 => data.needs["live_mistral"]["result"] = json!("failure"),
            2 => data.jobs["jobs"][10]["conclusion"] = json!("failure"),
            3 => {
                data.jobs["jobs"].as_array_mut().unwrap().remove(10);
            }
            4 => {
                let duplicate = data.jobs["jobs"][10].clone();
                data.jobs["jobs"].as_array_mut().unwrap().push(duplicate);
            }
            5 => data.jobs["jobs"][10]["run_attempt"] = json!(1),
            6 => data.jobs["jobs"][10]["head_sha"] = json!("d".repeat(40)),
            7 => data.jobs["jobs"][10]["status"] = json!("in_progress"),
            8 => data.jobs["jobs"][10]["conclusion"] = json!("unknown"),
            9 => data.jobs["jobs"][10]["run_attempt"] = json!(3),
            10 => {
                data.env.insert("JOBS_API_STATUS".into(), "1".into());
            }
            11 => {
                data.env
                    .insert("DETERMINISTIC_RESULT".into(), "failure".into());
            }
            12 => {
                data.env.insert("PACKAGE_RESULT".into(), "failure".into());
            }
            13 => data.jobs["jobs"][3]["conclusion"] = json!("failure"),
            14 => data.catalog = "schema_version=2".into(),
            15 => {
                data.catalog = data
                    .catalog
                    .replace("official_package_count = 0", "official_package_count = 1")
            }
            16 => data.catalog = data.catalog.replace("enabled = true", "enabled = false"),
            17 => data.catalog = data.catalog.replace("ubuntu-latest", "unknown-os"),
            18 => {
                data.env
                    .insert("CATALOG_CHECKOUT_OUTCOME".into(), "failure".into());
            }
            19 => {
                data.env
                    .insert("LIVE_MISTRAL_ENABLED".into(), "FALSE".into());
            }
            20 => {
                let mut value = record("mistral", "pass");
                value["probe_id"] = record("openai", "pass")["probe_id"].clone();
                data.needs["live_mistral"]["outputs"]["evidence"] = json!(value.to_string());
            }
            21 => {
                data.env.insert(
                    "GITHUB_REPOSITORY".into(),
                    "bad](https://evil.example)".into(),
                );
            }
            _ => unreachable!(),
        }
        let (output, summary) = data.run();
        assert!(!output.status.success(), "case {case}");
        assert!(
            summary.contains("BLOCKED") && !summary.contains("Product Qualification: Passed"),
            "case {case}"
        );
    }
    let mut skipped = Dashboard::new();
    skipped
        .env
        .insert("LIVE_MISTRAL_ENABLED".into(), "false".into());
    skipped.jobs["jobs"].as_array_mut().unwrap().remove(10);
    skipped.needs["live_mistral"] = json!({"result":"skipped","outputs":{}});
    let (output, summary) = skipped.run();
    assert!(output.status.success());
    let note = "Live testing excludes Mistral";
    assert!(summary.contains("✅ **Product Qualification: Passed**"));
    assert!(summary.find(note).unwrap() < summary.find("- Candidate:").unwrap());
    assert_eq!(summary.matches("Mistral").count(), 1);
    skipped.env.remove("LIVE_MISTRAL_ENABLED");
    let (output, summary) = skipped.run();
    assert!(output.status.success());
    assert!(summary.contains("not configured") && !summary.contains(note));
    // Unenrollment may explain an absent job, never duplicate or contradictory jobs.
    for case in 0..3 {
        let mut bad = Dashboard::new();
        bad.env
            .insert("LIVE_MISTRAL_ENABLED".into(), "false".into());
        bad.needs["live_mistral"] = json!({"result":"skipped","outputs":{}});
        match case {
            0 => {
                let duplicate = bad.jobs["jobs"][10].clone();
                bad.jobs["jobs"].as_array_mut().unwrap().push(duplicate);
            }
            1 => bad.jobs["jobs"][10]["head_sha"] = json!("d".repeat(40)),
            2 => bad.jobs["jobs"][10]["run_attempt"] = json!(0),
            _ => unreachable!(),
        }
        assert!(!bad.run().0.status.success());
    }
    let mut reused = Dashboard::new();
    reused.jobs["jobs"][10]["run_attempt"] = json!(1);
    let mut old = record("mistral", "pass");
    old["run_attempt"] = json!("1");
    reused.needs["live_mistral"]["outputs"]["evidence"] = json!(old.to_string());
    assert!(reused.run().0.status.success());
    // GitHub also presents carried jobs under the new attempt number.
    reused.jobs["jobs"][10]["run_attempt"] = json!(2);
    let (result, summary) = reused.run();
    assert!(result.status.success());
    assert!(summary.contains("evidence attempt 1"));
    reused.needs["live_mistral"]["result"] = json!("failure");
    assert!(!reused.run().0.status.success());
    let mut injected = Dashboard::new();
    injected.jobs["jobs"][0]["completed_at"] = json!("<script>alert('x')</script>|\nline");
    injected.jobs["jobs"][0]["html_url"] =
        json!("https://github.com/cargo-ai/cargo-ai/actions/runs/123/job/1)evil");
    let (_, summary) = injected.run();
    assert!(!summary.contains("<script>") && !summary.contains(")evil"));
}

#[test]
fn actual_dashboard_requires_correlated_security_job_and_dependency_success() {
    let happy = Dashboard::new();
    let (output, summary) = happy.run();
    assert!(output.status.success());
    assert!(summary.contains("| Security | Dependency advisory audit | required | ✅ pass |"));
    assert!(summary.contains(
        "[Security audit](https://github.com/cargo-ai/cargo-ai/actions/runs/123/job/456)"
    ));

    for result in ["failure", "skipped", "cancelled", "", "unknown"] {
        let mut data = Dashboard::new();
        data.env.insert("SECURITY_RESULT".into(), result.into());
        let (output, summary) = data.run();
        assert!(!output.status.success(), "security dependency {result:?}");
        assert!(summary.contains("BLOCKED"));
        assert!(!summary.contains("| Security | Dependency advisory audit | required | ✅ pass |"));
    }
    let mut missing_result = Dashboard::new();
    missing_result.env.remove("SECURITY_RESULT");
    assert!(!missing_result.run().0.status.success());

    for case in 0..12 {
        let mut data = Dashboard::new();
        let jobs = data.jobs["jobs"].as_array_mut().unwrap();
        match case {
            0 => {
                jobs.pop();
            }
            1 => jobs.last_mut().unwrap()["conclusion"] = json!("failure"),
            2 => jobs.last_mut().unwrap()["conclusion"] = json!("skipped"),
            3 => jobs.last_mut().unwrap()["conclusion"] = json!("cancelled"),
            4 => jobs.last_mut().unwrap()["head_sha"] = json!("d".repeat(40)),
            5 => {
                let duplicate = jobs.last().unwrap().clone();
                jobs.push(duplicate);
            }
            6 => jobs.last_mut().unwrap()["status"] = json!("in_progress"),
            7 => jobs.last_mut().unwrap()["conclusion"] = Value::Null,
            8 => jobs.last_mut().unwrap()["conclusion"] = json!("unknown"),
            9 => jobs.last_mut().unwrap()["run_attempt"] = json!(0),
            10 => jobs.last_mut().unwrap()["run_attempt"] = json!(3),
            11 => {
                let mut previous = jobs.last().unwrap().clone();
                previous["run_attempt"] = json!(1);
                jobs.last_mut().unwrap()["conclusion"] = json!("failure");
                jobs.push(previous);
            }
            _ => unreachable!(),
        }
        let (output, summary) = data.run();
        assert!(!output.status.success(), "security job case {case}");
        assert!(summary.contains("BLOCKED"), "security job case {case}");
        assert!(!summary.contains("Product Qualification: Passed"));
    }

    // Successful dependencies from an earlier attempt remain valid on reruns.
    let mut carried = Dashboard::new();
    carried.jobs["jobs"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["run_attempt"] = json!(1);
    assert!(carried.run().0.status.success());
    let mut rerun = Dashboard::new();
    let jobs = rerun.jobs["jobs"].as_array_mut().unwrap();
    let mut previous = jobs.last().unwrap().clone();
    previous["run_attempt"] = json!(1);
    previous["conclusion"] = json!("failure");
    jobs.push(previous);
    assert!(rerun.run().0.status.success());
}

#[test]
fn actual_catalog_entrypoint_confines_identity_and_outputs() {
    let fixture = Fixture::new();
    let path = fixture.path("catalog-é.toml");
    fs::write(&path, catalog()).unwrap();
    let run = |repo: &str, sha: &str, declaration: &str| {
        let _ = fs::remove_file(fixture.path("output"));
        fixture
            .command("catalog")
            .env("CATALOG_PATH", &path)
            .env("REQUESTED_PACKAGE_REPOSITORY", repo)
            .env("REQUESTED_PACKAGE_SHA", sha)
            .env("REQUESTED_DECLARATION_PATH", declaration)
            .output()
            .unwrap()
    };
    assert!(run("", "", "").status.success());
    assert!(fs::read_to_string(fixture.path("output"))
        .unwrap()
        .contains("repository=cargo-ai/cargo-ai-qualification-canary\n"));
    assert!(run(
        "cargo-ai/cargo-ai-qualification-canary",
        &"b".repeat(40),
        "déclarations/check.toml"
    )
    .status
    .success());
    assert!(fs::read_to_string(fixture.path("output"))
        .unwrap()
        .contains("declaration=déclarations/check.toml\n"));
    for path in [
        "../escape",
        "a/../escape",
        "/absolute",
        "C:\\escape",
        "a\\..\\escape",
        "x\nsha=injected",
        "./bad",
        "a//b",
    ] {
        assert!(!run("", "", path).status.success(), "{path}");
        assert!(!fixture.path("output").exists());
    }
    assert!(!run("unknown/package", &"a".repeat(40), "test.toml")
        .status
        .success());
    assert!(
        !run("cargo-ai/cargo-ai-qualification-canary", "develop", "")
            .status
            .success()
    );
    fs::write(
        &path,
        format!(
            "{}\n{}",
            catalog(),
            catalog()
                .split("[[qualification_canaries]]")
                .nth(1)
                .map(|s| format!("[[qualification_canaries]]{s}"))
                .unwrap()
        ),
    )
    .unwrap();
    assert!(!run("", "", "").status.success());
    assert!(!run(
        "cargo-ai/cargo-ai-qualification-canary",
        &"a".repeat(40),
        ""
    )
    .status
    .success());
    fs::write(&path, [0xff]).unwrap();
    assert!(!run("", "", "").status.success());
    fs::write(&path, catalog()).unwrap();
    assert!(!fixture
        .command("catalog")
        .env("CATALOG_PATH", &path)
        .env("REQUESTED_PACKAGE_REPOSITORY", "")
        .env("REQUESTED_PACKAGE_SHA", "")
        .env("REQUESTED_DECLARATION_PATH", "")
        .env("GITHUB_OUTPUT", fixture.path("missing-parent/output"))
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn actual_probe_entrypoint_rejects_failed_harness_and_stale_or_unsafe_reports() {
    let fixture = Fixture::new();
    // A tiny Rust process fixture stands in for Cargo, not for the gate being tested.
    let source = fixture.path("fixture.rs");
    fs::write(&source, r###"
use std::{env,fs};
fn main() {
 let args:Vec<_>=env::args().skip(1).collect();
 assert_eq!(&args[..4], ["test","--locked","--test","provider_smoke"]);
 assert_eq!(&args[5..], ["--","--ignored","--exact"]);
 let provider=if args[4] == "typesafe_smoke::live_typesafe_journey_uses_isolated_stdin_credentials" { "typesafe" } else {args[4].strip_prefix("live_").unwrap().strip_suffix("_smoke_uses_isolated_stdin_credentials").unwrap()};
 let mode=env::var("FIXTURE_MODE").unwrap();
 if mode=="missing" {return;}
 let path=env::var("CARGO_AI_QUALIFICATION_REPORT").unwrap();
 let nonce=if mode=="stale" {"b".repeat(32)} else {env::var("CARGO_AI_QUALIFICATION_PROBE").unwrap()};
 let retrying=mode=="retry_pass" || mode=="retry_exhausted";
 let transient=retrying && (mode=="retry_exhausted" || path.ends_with("result-1.json"));
 let outcome=if transient {"failure"} else if mode=="rate_limited" {"rate_limited"} else if mode=="failure" {"failure"} else {"pass"};
 let raw=format!(r##"{{"schema_version":1,"candidate":"{}","provider":"{}","run_id":"123","run_attempt":"2","probe_id":"{}","outcome":"{}"}}"##,env::var("CARGO_AI_SHA").unwrap(),provider,nonce,outcome);
 let raw=if retrying {raw.trim_end_matches('}').to_string()+&format!(",\"diagnostic\":\"{}\"}}",if transient {"server_error"} else {"none"})} else {raw};
 let raw=if provider=="typesafe" {raw.trim_end_matches('}').to_string()+&format!(r##","journey":{{"requested_model":"jev-1.13.0","returned_models":["jev-1.13.0"],"requests_started":8,"completed_cases":{}}}{} }}"##, if outcome=="pass" {8} else {7}, if retrying {String::new()} else {format!(",\"diagnostic\":\"{}\"",if mode=="rate_limited" {"rate_limited"} else if mode=="pass" {"none"} else {"execution_failure"})})} else {raw};
 fs::write(path,if mode=="malformed" {"secret-marker".into()} else {raw}).unwrap();
 if mode=="harness_failure" {std::process::exit(3);}
}
"###).unwrap();
    let bin_dir = fixture.path("bin");
    fs::create_dir(&bin_dir).unwrap();
    let stub = bin_dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    assert!(Command::new("rustc")
        .arg(&source)
        .args(["--edition=2021", "-o"])
        .arg(&stub)
        .status()
        .unwrap()
        .success());
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(&fixture.0)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(git(&["init"]).status.success());
    assert!(git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "fixture"
    ])
    .status
    .success());
    let candidate = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let paths = std::iter::once(bin_dir)
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    for provider in ["openai", "anthropic", "mistral", "typesafe"] {
        for mode in [
            "pass",
            "rate_limited",
            "failure",
            "missing",
            "stale",
            "malformed",
            "harness_failure",
            "retry_pass",
            "retry_exhausted",
        ] {
            if mode.starts_with("retry_") && !matches!(provider, "mistral" | "typesafe") {
                continue;
            }
            let _ = fs::remove_file(fixture.path("output"));
            let result = fixture
                .command("probe")
                .arg(provider)
                .env("PATH", std::env::join_paths(&paths).unwrap())
                .env("CARGO_AI_SHA", &candidate)
                .env("GITHUB_RUN_ID", "123")
                .env("GITHUB_RUN_ATTEMPT", "2")
                .env("FIXTURE_MODE", mode)
                .output()
                .unwrap();
            let accepted = (mode == "pass" || (mode == "retry_pass" && provider != "typesafe"))
                || (mode == "rate_limited" && matches!(provider, "mistral" | "typesafe"));
            assert_eq!(
                result.status.success(),
                accepted,
                "{provider}/{mode}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            if accepted || mode == "failure" || mode == "rate_limited" || mode.starts_with("retry_")
            {
                let raw = fs::read_to_string(fixture.path("output")).unwrap();
                assert_eq!(raw.lines().count(), 1);
                let record =
                    Record::parse(raw.trim().strip_prefix("evidence=").unwrap().as_bytes())
                        .unwrap();
                if mode.starts_with("retry_") {
                    assert_eq!(
                        record.attempts.len(),
                        if provider == "typesafe" {
                            1
                        } else if mode == "retry_pass" {
                            2
                        } else {
                            3
                        }
                    );
                    assert_eq!(
                        record.attempts[0].diagnostic,
                        qualification_policy::Diagnostic::ServerError
                    );
                }
            } else {
                assert!(!fixture.path("output").exists());
            }
            assert!(!String::from_utf8_lossy(&result.stderr).contains("secret-marker"));
            assert!(!fs::read_dir(&fixture.0).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("provider-qualification-")));
        }
    }
    let result = fixture
        .command("probe")
        .arg("mistral")
        .env("CARGO_AI_SHA", "a".repeat(40))
        .env("GITHUB_RUN_ID", "123")
        .env("GITHUB_RUN_ATTEMPT", "2")
        .output()
        .unwrap();
    assert!(!result.status.success());
}

fn with_official(mut data: Dashboard) -> Dashboard {
    data.catalog = data
        .catalog
        .replace("official_package_count = 0", "official_package_count = 1");
    data.catalog.push_str(&format!("\n[[official_packages]]\nrepository = \"cargo-ai/cargo-ai\"\nrevision = \"{}\"\ndeclaration_path = \"examples/animal-patrol/cargo-ai-qualification.toml\"\nplatforms = [\"ubuntu-latest\", \"macos-latest\", \"windows-latest\"]\nenabled = true\nrelease_required = true\n", "b".repeat(40)));
    data.env
        .insert("OFFICIAL_PACKAGE_RESULT".into(), "success".into());
    for os in ["ubuntu-latest", "macos-latest", "windows-latest"] {
        data.jobs["jobs"]
            .as_array_mut()
            .unwrap()
            .push(Dashboard::job(&format!(
                "Official package qualification ({os})"
            )));
    }
    data
}

#[test]
fn official_package_requires_its_own_complete_platform_evidence() {
    assert!(with_official(Dashboard::new()).run().0.status.success());
    for case in 0..8 {
        let mut data = with_official(Dashboard::new());
        let jobs = data.jobs["jobs"].as_array_mut().unwrap();
        match case {
            0 => {
                jobs.pop();
            }
            1 => jobs.last_mut().unwrap()["conclusion"] = json!("failure"),
            2 => jobs.last_mut().unwrap()["conclusion"] = json!("skipped"),
            3 => jobs.last_mut().unwrap()["head_sha"] = json!("d".repeat(40)),
            4 => {
                let duplicate = jobs.last().unwrap().clone();
                jobs.push(duplicate);
            }
            5 => {
                data.env
                    .insert("OFFICIAL_PACKAGE_RESULT".into(), "failure".into());
            }
            6 => data.catalog = data.catalog.replace("examples/animal-patrol/", "../"),
            7 => data.catalog = data.catalog.replace(&"b".repeat(40), "develop"),
            _ => unreachable!(),
        }
        assert!(!data.run().0.status.success(), "case {case}");
    }
    let fixture = Fixture::new();
    let data = with_official(Dashboard::new());
    fs::write(fixture.path("catalog.toml"), data.catalog).unwrap();
    let output = fixture
        .command("catalog")
        .env("CATALOG_PATH", fixture.path("catalog.toml"))
        .env("REQUESTED_OFFICIAL_PACKAGE", "true")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = fs::read_to_string(fixture.path("output")).unwrap();
    assert!(output.contains(&format!("sha={}\n", "b".repeat(40))));
    assert!(output.contains("declaration=examples/animal-patrol/cargo-ai-qualification.toml\n"));
}

#[test]
fn transient_retry_classification_and_history_are_bounded() {
    use qualification_policy::Diagnostic as D;
    for diagnostic in [D::RateLimited, D::ServerError, D::Connectivity, D::Timeout] {
        assert!(diagnostic.retryable());
    }
    for diagnostic in [
        D::None,
        D::Unspecified,
        D::Unauthorized,
        D::ModelNotFound,
        D::InvalidRequest,
        D::InvalidResponse,
        D::ExecutionFailure,
        D::Unknown,
    ] {
        assert!(!diagnostic.retryable());
    }
    let mut value = record("xai", "pass");
    value["diagnostic"] = json!("none");
    value["attempts"] = json!([
        {"outcome":"failure","diagnostic":"server_error"},
        {"outcome":"pass","diagnostic":"none"}
    ]);
    assert!(Record::parse(value.to_string().as_bytes()).is_ok());
    value["attempts"][0]["diagnostic"] = json!("unauthorized");
    assert!(Record::parse(value.to_string().as_bytes()).is_err());
    value["attempts"] = json!(vec![
        json!({"outcome":"failure","diagnostic":"server_error"});
        4
    ]);
    assert!(Record::parse(value.to_string().as_bytes()).is_err());
}

#[test]
fn jev_journey_requires_complete_bounded_sanitized_evidence() {
    let valid = record("typesafe", "pass");
    assert!(Record::parse(valid.to_string().as_bytes()).is_ok());
    for (field, value) in [
        ("requests_started", json!(9)),
        ("completed_cases", json!(7)),
        ("returned_models", json!([])),
        ("returned_models", json!(["model\n::warning::injection"])),
        ("requested_model", json!("[model](https://example.invalid)")),
        ("requested_model", json!("x".repeat(129))),
    ] {
        let mut invalid = valid.clone();
        invalid["journey"][field] = value;
        assert!(
            Record::parse(invalid.to_string().as_bytes()).is_err(),
            "{field}"
        );
    }
    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("journey");
    assert!(Record::parse(missing.to_string().as_bytes()).is_err());
    let mut wrong = valid.clone();
    wrong["provider"] = json!("mistral");
    assert!(Record::parse(wrong.to_string().as_bytes()).is_err());
    let mut retried = valid;
    retried["attempts"] = json!([
        {"outcome":"failure","diagnostic":"server_error"},
        {"outcome":"pass","diagnostic":"none"}
    ]);
    assert!(Record::parse(retried.to_string().as_bytes()).is_err());
    let limited = record("typesafe", "rate_limited");
    assert!(Record::parse(limited.to_string().as_bytes()).is_ok());
    let mut untyped = limited;
    untyped["diagnostic"] = json!("unknown");
    assert!(Record::parse(untyped.to_string().as_bytes()).is_err());
}

#[test]
fn jev_workflows_preserve_enrollment_identity_and_secret_scope() {
    let standalone =
        include_str!("../.github/workflows/live-provider-conformance.yml").replace("\r\n", "\n");
    let umbrella =
        include_str!("../.github/workflows/release-qualification.yml").replace("\r\n", "\n");
    // Exercise both checkout encodings on every host, retaining all assertions.
    for newline in ["\n", "\r\n"] {
        assert_jev_workflow_contract(
            &standalone.replace('\n', newline),
            &umbrella.replace('\n', newline),
        );
    }
}

fn assert_jev_workflow_contract(standalone: &str, umbrella: &str) {
    let standalone = standalone.replace("\r\n", "\n");
    let umbrella = umbrella.replace("\r\n", "\n");
    for (workflow, job, after) in [
        (standalone.as_str(), "  typesafe:\n", None),
        (
            umbrella.as_str(),
            "  live_typesafe:\n",
            Some("  summary:\n"),
        ),
    ] {
        assert!(workflow.contains("      typesafe_model:\n"));
        let (_, rest) = workflow.split_once(job).unwrap();
        let section = after.map_or(rest, |end| rest.split_once(end).unwrap().0);
        for required in [
            "name: Live TypeSafe Jev conformance",
            "environment: live-provider-ci",
            "vars.LIVE_TYPESAFE_ENABLED",
            "[[ \"$PROVIDER_ENABLED\" == \"true\" ]]",
            "[[ \"$CARGO_AI_SHA\" == \"$TRUSTED_TRIGGER_SHA\" ]]",
            "TYPESAFE_API_KEY: ${{ secrets.TYPESAFE_API_KEY }}",
            "TYPESAFE_MODEL: ${{ inputs.typesafe_model || vars.TYPESAFE_MODEL }}",
            "cargo run --locked --example qualification-gate -- probe typesafe",
            "persist-credentials: false",
        ] {
            assert!(section.contains(required), "missing {required}");
        }
        assert_eq!(workflow.matches("secrets.TYPESAFE_API_KEY").count(), 1);
        for other in ["OPENAI", "ANTHROPIC", "GEMINI", "XAI", "MISTRAL"] {
            assert!(!section.contains(&format!("secrets.{other}_API_KEY")));
        }
        assert!(
            workflow.contains("permissions:\n  contents: read\n")
                || workflow.contains("permissions:\n  actions: read\n  contents: read\n")
        );
        assert!(!workflow.contains("pull_request_target:"));
    }
    assert!(standalone.contains("          - typesafe\n"));
    assert_eq!(standalone.matches("mistral|typesafe|all)").count(), 6);
    assert!(umbrella.contains("live_mistral, live_typesafe]"));
    assert!(umbrella.contains("LIVE_TYPESAFE_ENABLED: ${{ vars.LIVE_TYPESAFE_ENABLED }}"));
    assert!(umbrella.contains("\"Live TypeSafe Jev conformance\""));
    assert!(umbrella
        .split_once("  live_typesafe:\n")
        .unwrap()
        .1
        .split_once("  summary:\n")
        .unwrap()
        .0
        .contains("evidence: ${{ steps.probe.outputs.evidence }}"));
}

#[test]
fn jev_dashboard_distinguishes_pass_partial_warning_and_unconfigured() {
    let good = Dashboard::new();
    let (result, summary) = good.run();
    assert!(result.status.success());
    assert!(
        summary.contains("TypeSafe Jev")
            && summary.contains("jev-1.13.0")
            && summary.contains("8/8 cases")
    );
    let mut limited = Dashboard::new();
    limited.outcome("typesafe", "rate_limited");
    let (result, summary) = limited.run();
    assert!(result.status.success());
    assert!(summary.contains("not verified — rate limited") && summary.contains("7/8 cases"));
    let mut disabled = Dashboard::new();
    disabled
        .env
        .insert("LIVE_TYPESAFE_ENABLED".into(), "false".into());
    disabled.jobs["jobs"]
        .as_array_mut()
        .unwrap()
        .retain(|job| job["name"] != "Live TypeSafe Jev conformance");
    disabled.needs["live_typesafe"] = json!({"result":"skipped","outputs":{}});
    let (result, summary) = disabled.run();
    assert!(result.status.success());
    assert!(summary.contains("Live testing excludes TypeSafe Jev"));
    for mode in ["missing", "partial", "unenrolled", "malformed"] {
        let mut data = Dashboard::new();
        match mode {
            "missing" => data.needs["live_typesafe"]["outputs"] = json!({}),
            "partial" => {
                let mut partial = record("typesafe", "pass");
                partial["journey"]["completed_cases"] = json!(7);
                data.needs["live_typesafe"]["outputs"]["evidence"] = json!(partial.to_string());
            }
            "unenrolled" => {
                data.env
                    .insert("LIVE_TYPESAFE_ENABLED".into(), "false".into());
            }
            "malformed" => {
                data.needs["live_typesafe"]["outputs"]["evidence"] = json!("private-marker")
            }
            _ => unreachable!(),
        }
        let (result, summary) = data.run();
        assert!(!result.status.success(), "{mode}");
        assert!(!summary.contains("private-marker"));
    }
}

#[test]
fn dashboard_requires_every_parallel_native_stage() {
    for stage in [
        "Deterministic tests",
        "Generated provider parity",
        "Installation qualification",
    ] {
        for os in ["ubuntu-latest", "macos-latest", "windows-latest"] {
            let name = format!("{stage} ({os})");
            for outcome in ["missing", "failure", "cancelled", "skipped"] {
                let mut data = Dashboard::new();
                let jobs = data.jobs["jobs"].as_array_mut().unwrap();
                let index = jobs.iter().position(|job| job["name"] == name).unwrap();
                if outcome == "missing" {
                    jobs.remove(index);
                } else {
                    jobs[index]["conclusion"] = json!(outcome);
                }
                assert!(!data.run().0.status.success(), "{name}: {outcome}");
            }
        }
    }
}

struct DiscoveryFixture {
    fixture: Fixture,
    path: std::ffi::OsString,
}
impl DiscoveryFixture {
    fn new() -> Self {
        let fixture = Fixture::new();
        let source = fixture.path("discovery_fixture.rs");
        fs::write(&source, r###"
use std::{env,fs,io::{self,Read,Write}};
fn main() {
 let role=std::path::Path::new(&env::args().next().unwrap()).file_stem().unwrap().to_string_lossy().into_owned();
 let args:Vec<_>=env::args().skip(1).collect();
 let mode=env::var("DISCOVERY_FIXTURE_MODE").unwrap();
 let root=std::path::PathBuf::from(env::var("DISCOVERY_FIXTURE_ROOT").unwrap());
 let mut log=fs::OpenOptions::new().create(true).append(true).open(root.join("calls")).unwrap();
 writeln!(log,"{role}:{}",args.join(" ")).unwrap();
 if role=="git" {
  assert_eq!(args,["rev-parse","HEAD"]);
  if mode=="git_failure" {std::process::exit(2)}
  if mode=="git_stale" {println!("{}","b".repeat(40))} else {println!("{}","a".repeat(40))}
  return;
 }
 for provider in ["OPENAI","ANTHROPIC","GEMINI","XAI","MISTRAL","TYPESAFE"] {
  assert!(env::var_os(format!("{provider}_API_KEY")).is_none(),"provider key inherited");
 }
 if role=="cargo" {
  assert_eq!(args,["build","--locked","--bin","cargo-ai"]);
  if mode=="build_failure" {std::process::exit(3)}
  return;
 }
 assert_eq!(role,"cargo-ai");
 assert_eq!(&args[..3],["models","list","--server"]);
 assert_eq!(&args[4..],["--auth","api_key","--stdin","--output-format","json","--output-schema-version","1"]);
 assert_eq!(env::var("CARGO_AI_DISABLE_KEYCHAIN").unwrap(),"1");
 let home=std::path::PathBuf::from(env::var("CARGO_AI_HOME").unwrap());
 assert!(!home.exists());
 assert!(home.starts_with(&root));
 assert_eq!(home.file_name().unwrap(),"absent-home");
 let mut key=String::new();io::stdin().read_to_string(&mut key).unwrap();
 assert_eq!(key,"fixture-private-key");
 if mode=="persist" {fs::create_dir(&home).unwrap();fs::write(home.join("config.json"),"fixture").unwrap()}
 if mode=="stderr_secret" {eprintln!("{key}")}
 if mode=="stdout_secret" {print!("{key}");return}
 if mode=="oversized" {print!("{}","x".repeat(8*1024*1024+1));return}
 if mode=="malformed" {print!("private-response-marker");return}
 print!("{}",fs::read_to_string(root.join("response.json")).unwrap());
 if mode=="cli_failure" {std::process::exit(4)}
}
"###).unwrap();
        let bin = fixture.path("bin");
        fs::create_dir(&bin).unwrap();
        let executable = bin.join(format!("git{}", std::env::consts::EXE_SUFFIX));
        assert!(Command::new("rustc")
            .arg(&source)
            .args(["--edition=2021", "-o"])
            .arg(&executable)
            .status()
            .unwrap()
            .success());
        fs::copy(
            &executable,
            bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        fs::create_dir_all(fixture.path("target/debug")).unwrap();
        fs::copy(
            &executable,
            fixture.path(&format!(
                "target/debug/cargo-ai{}",
                std::env::consts::EXE_SUFFIX
            )),
        )
        .unwrap();
        let paths = std::iter::once(bin)
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))
            .collect::<Vec<_>>();
        Self {
            fixture,
            path: std::env::join_paths(paths).unwrap(),
        }
    }
    fn response(provider: &str) -> Value {
        json!({"schema_version":1,"payload_schema":"cargo-ai.models.list.v1","command":"models list",
            "outcome":"succeeded","error":null,"completion":{"terminal":true,"complete":true},
            "data":{"schema_version":1,"provider":provider,"auth":"api_key",
                "connection":{"endpoint":"https://fixture.invalid","profile":null},
                "fetched_at":"2026-09-29T12:00:00Z","source":"live","cache":null,
                "complete":true,"continuation":null,"pages_fetched":1,
                "models":[{"id":"exact-opaque-id","name":null,"metadata":{},
                    "metadata_source":"provider","invocation_access":"unverified"}],
                "invocation_access":"unverified"}})
    }
    fn run(
        &self,
        provider: &str,
        mode: &str,
        candidate: &str,
        key: &str,
        response: &Value,
    ) -> (Output, String) {
        for name in ["calls", "summary", "output"] {
            let _ = fs::remove_file(self.fixture.path(name));
        }
        fs::write(self.fixture.path("response.json"), response.to_string()).unwrap();
        let mut command = self.fixture.command("discover");
        command
            .arg(provider)
            .env("PATH", &self.path)
            .env("CARGO_AI_SHA", candidate)
            .env("DISCOVERY_FIXTURE_MODE", mode)
            .env("DISCOVERY_FIXTURE_ROOT", &self.fixture.0);
        for name in PROVIDERS {
            command.env(
                format!("{}_API_KEY", name.to_uppercase()),
                "unused-fixture-key",
            );
        }
        command.env(format!("{}_API_KEY", provider.to_uppercase()), key);
        let output = command.output().unwrap();
        let summary = fs::read_to_string(self.fixture.path("summary")).unwrap_or_default();
        let public = format!(
            "{}{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            summary
        );
        assert!(
            !public.contains("fixture-private-key") && !public.contains("private-response-marker")
        );
        assert!(!self.fixture.path("isolated-home").exists());
        assert!(!self.fixture.path("output").exists());
        assert!(!fs::read_dir(&self.fixture.0).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("provider-qualification-")));
        (output, summary)
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.fixture.path("calls")).unwrap_or_default()
    }
}

#[test]
fn discovery_entrypoint_confines_keys_listing_and_exact_candidate() {
    let fixture = DiscoveryFixture::new();
    for provider in ["openai", "anthropic", "gemini", "xai", "mistral"] {
        let (output, summary) = fixture.run(
            provider,
            "pass",
            &"a".repeat(40),
            "  fixture-private-key  ",
            &DiscoveryFixture::response(provider),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            summary.contains("complete model listing verified; 1 IDs")
                && summary.contains("no inference; no retry")
        );
        assert!(!summary.contains("exact-opaque-id"));
        assert_eq!(fixture.calls().lines().count(), 3);
        assert!(fixture
            .calls()
            .contains("cargo:build --locked --bin cargo-ai"));
        assert!(fixture.calls().contains(&format!("cargo-ai:models list --server {provider} --auth api_key --stdin --output-format json --output-schema-version 1")));
    }
    let mut empty = DiscoveryFixture::response("openai");
    empty["data"]["models"] = json!([]);
    let (output, summary) = fixture.run(
        "openai",
        "pass",
        &"a".repeat(40),
        "fixture-private-key",
        &empty,
    );
    assert!(output.status.success() && summary.contains("0 IDs"));
    for (mode, candidate) in [
        ("git_stale", "a".repeat(40)),
        ("git_failure", "a".repeat(40)),
        ("pass", "not-an-exact-sha".into()),
    ] {
        let (output, summary) =
            fixture.run("openai", mode, &candidate, "fixture-private-key", &empty);
        assert!(!output.status.success() && summary.is_empty());
        assert!(!fixture.calls().contains("cargo:"));
    }
    for provider in ["typesafe", "ollama", "unknown"] {
        assert!(!fixture
            .run(
                provider,
                "pass",
                &"a".repeat(40),
                "fixture-private-key",
                &empty
            )
            .0
            .status
            .success());
        assert!(fixture.calls().is_empty());
    }
    for key in [
        "".into(),
        " \t ".into(),
        "fixture-private-key\n".into(),
        "x".repeat(16 * 1024 + 1),
    ] {
        assert!(!fixture
            .run("openai", "pass", &"a".repeat(40), &key, &empty)
            .0
            .status
            .success());
        assert!(!fixture.calls().contains("cargo:"));
    }
}

#[test]
fn discovery_entrypoint_rejects_unsafe_incomplete_and_persisting_results_without_retry() {
    let fixture = DiscoveryFixture::new();
    let valid = DiscoveryFixture::response("openai");
    for mode in [
        "build_failure",
        "cli_failure",
        "malformed",
        "stdout_secret",
        "stderr_secret",
        "oversized",
        "persist",
    ] {
        let (output, summary) = fixture.run(
            "openai",
            mode,
            &"a".repeat(40),
            "fixture-private-key",
            &valid,
        );
        assert!(!output.status.success() && summary.is_empty(), "{mode}");
        assert_eq!(
            fixture.calls().lines().count(),
            if mode == "build_failure" { 2 } else { 3 }
        );
    }
    for case in 0..17 {
        let mut response = valid.clone();
        match case {
            0 => response["data"]["complete"] = json!(false),
            1 => response["outcome"] = json!("partial"),
            2 => response["data"]["provider"] = json!("mistral"),
            3 => response["completion"]["complete"] = json!(false),
            4 => response["data"]["source"] = json!("cache"),
            5 => response["data"]["cache"] = json!({"age":0}),
            6 => response["data"]["continuation"] = json!({"available":false}),
            7 => response["data"]["pages_fetched"] = json!(21),
            8 => {
                response["data"]["connection"]["endpoint"] = json!(
                "https://user:private-response-marker@fixture.invalid?key=private-response-marker"
            )
            }
            9 => response["data"]["models"][0]["id"] = json!(""),
            10 => response["data"]["models"][0]["invocation_access"] = json!("verified"),
            11 => {
                let duplicate = response["data"]["models"][0].clone();
                response["data"]["models"]
                    .as_array_mut()
                    .unwrap()
                    .push(duplicate);
            }
            12 => {
                response["data"]
                    .as_object_mut()
                    .unwrap()
                    .remove("schema_version");
            }
            13 => {
                response["data"]["models"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("name");
            }
            14 => response["payload_schema"] = json!("cargo-ai.run.v1"),
            15 => response["data"]["auth"] = json!("none"),
            16 => {
                response.as_object_mut().unwrap().remove("error");
            }
            _ => unreachable!(),
        }
        let (output, summary) = fixture.run(
            "openai",
            "pass",
            &"a".repeat(40),
            "fixture-private-key",
            &response,
        );
        assert!(
            !output.status.success() && summary.is_empty(),
            "case {case}"
        );
        assert_eq!(fixture.calls().lines().count(), 3);
    }
}
