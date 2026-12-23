//! Direct text selection through the interpreted CLI and isolated loopback providers.
use super::*;
use serde_json::json;

const MODEL: &str = "manual/Unlisted:V2";
const CHAT: &str = "/v1/chat/completions";

fn cli(fixture: &Fixture) -> Command {
    let mut command = fixture.isolated_command(env!("CARGO_BIN_EXE_cargo-ai"));
    command
        .arg("--no-update-check")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");
    command
}

fn run(fixture: &Fixture) -> Command {
    let mut command = cli(fixture);
    command
        .args(["run", "--config"])
        .arg(&fixture.definition)
        .args(["--profile", "fixture", "--model", MODEL]);
    command
}

fn ollama_fixture(url: &str) -> Fixture {
    let fixture = Fixture::new();
    let profile = format!(
        "secret_store='file'
[[profile]]
name='fixture'
server='ollama'
model='saved-model'
url='{url}{CHAT}'
auth_mode='none'
thinking={{mode='choice',value='high'}}"
    );
    fs::write(fixture.home.join("config.toml"), profile).unwrap();
    fixture
}

fn terminal(output: &Output, format: &str, expected: &str) -> Value {
    assert!(output.stderr.is_empty(), "{output:?}");
    let envelope: Value = if format == "ndjson" {
        let frames: Vec<Value> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let last = frames.last().unwrap();
        assert_eq!(last["event_type"], "operation_completed");
        last["data"].clone()
    } else {
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(envelope["outcome"], expected, "{envelope}");
    assert_eq!(output.status.success(), expected == "succeeded");
    envelope
}

fn assert_exact(terminal: &Value, setting: Value) {
    assert_eq!(terminal["payload_schema"], "cargo-ai.run.v1");
    let record = &terminal["data"]["thinking"]["records"][0];
    assert_eq!(record["scope"]["kind"], "invocation");
    let outcome = &record["outcome"];
    assert_eq!(outcome["requested"], setting);
    assert_eq!(outcome["effective"], setting);
    assert_eq!(outcome["source"], "invocation");
    assert_eq!(outcome["support"]["status"], "unknown");
    assert_eq!(outcome.get("fallback"), Some(&Value::Null));
    assert_eq!(terminal["warnings"], json!([]));
}

// Count all attempts on the route, including a possible retry with a different body.
fn capture_chat(
    server: &mut mockito::Server,
    command: &mut Command,
    status: usize,
) -> (Output, Value) {
    let tags = server.mock("GET", "/api/tags").expect(0).create();
    let show = server.mock("POST", "/api/show").expect(0).create();
    let (tx, rx) = std::sync::mpsc::channel();
    let inference = server
        .mock("POST", CHAT)
        .with_status(status)
        .with_body_from_request(move |request| {
            tx.send(request.body().unwrap().to_vec()).unwrap();
            if status == 200 {
                ollama_success_response(r#"{"status":"ok"}"#).into_bytes()
            } else {
                br#"{"error":{"message":"private-rejection-detail"}}"#.to_vec()
            }
        })
        .expect(1)
        .create();
    let output = command.output().unwrap();
    for route in [tags, show, inference] {
        route.assert();
        route.remove();
    }
    let body: Value = serde_json::from_slice(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["response_format"]["json_schema"]["strict"], true);
    (output, body)
}

#[test]
fn direct_text_request_is_identical_before_and_after_discovery() {
    let mut server = mockito::Server::new();
    let fixture = ollama_fixture(&server.url());
    let high = || {
        let mut command = run(&fixture);
        command.args(["--text-thinking", "high", "--max-output-tokens", "128"]);
        command
    };
    let (human, baseline) = capture_chat(&mut server, &mut high(), 200);
    assert!(human.status.success(), "{human:?}");
    assert!(!String::from_utf8_lossy(&human.stderr).contains("using provider default"));
    assert_eq!(baseline["reasoning_effort"], "high");
    assert_eq!(baseline["max_tokens"], 128);

    // Ollama reports levels through a separate detail request. Its catalog is ID-only.
    let detail = server
        .mock("POST", "/api/show")
        .with_body(r#"{"thinking":{"values":["low"],"default":"low"}}"#)
        .create();
    let output = cli(&fixture)
        .args([
            "models",
            "thinking",
            "--profile",
            "fixture",
            "--model",
            MODEL,
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    let response = terminal(&output, "json", "succeeded");
    assert_eq!(response["data"]["thinking"]["choices"][0]["value"], "low");
    detail.assert();
    detail.remove();
    let verify_high = |server: &mut mockito::Server, format: &str| {
        let (output, body) = capture_chat(server, high().args(["--output-format", format]), 200);
        assert_eq!(body, baseline);
        assert_exact(
            &terminal(&output, format, "succeeded"),
            json!({"mode":"choice","value":"high"}),
        );
    };
    verify_high(&mut server, "ndjson");
    for (status, models) in [
        (
            200,
            json!([{"name":MODEL,"thinking":{"values":["low"]},"metadata":{"supported_reasoning_levels":[{"effort":"low"}]}}]),
        ),
        (200, json!([{"name":MODEL}])),
        (200, json!([{"name":"replacement"}])),
        (200, json!([])),
        (500, json!([])),
    ] {
        let list = server
            .mock("GET", "/api/tags")
            .with_status(status)
            .with_body(json!({"models":models}).to_string())
            .create();
        let output = cli(&fixture)
            .args([
                "models",
                "list",
                "--profile",
                "fixture",
                "--output-format",
                "json",
            ])
            .output()
            .unwrap();
        if status == 200 {
            let result = terminal(&output, "json", "succeeded");
            let listed = result["data"]["models"].as_array().unwrap();
            assert_eq!(listed.len(), models.as_array().unwrap().len());
            for (item, input) in listed.iter().zip(models.as_array().unwrap()) {
                assert_eq!(item["id"], input["name"]);
                assert!(item["metadata"].get("supported_reasoning_levels").is_none());
            }
        } else {
            assert_eq!(
                terminal(&output, "json", "failed")["error"]["code"],
                "discovery.provider_failed"
            );
        }
        list.assert();
        list.remove();
        verify_high(&mut server, "json");
    }
}

#[test]
fn direct_text_default_toggles_and_literal_choices_do_not_change_saved_thinking() {
    let mut server = mockito::Server::new();
    let fixture = ollama_fixture(&server.url());
    for (value, wire, setting) in [
        ("default", None, json!({"mode":"provider_default"})),
        ("on", Some("medium"), json!({"mode":"on"})),
        ("off", Some("none"), json!({"mode":"off"})),
        (
            "choice:on",
            Some("on"),
            json!({"mode":"choice","value":"on"}),
        ),
        (
            "Custom-Ω",
            Some("Custom-Ω"),
            json!({"mode":"choice","value":"Custom-Ω"}),
        ),
    ] {
        let (output, body) = capture_chat(
            &mut server,
            run(&fixture).args(["--text-thinking", value, "--output-format", "json"]),
            200,
        );
        assert_eq!(body.get("reasoning_effort"), wire.map(Value::from).as_ref());
        assert_exact(&terminal(&output, "json", "succeeded"), setting);
    }

    let show = server
        .mock("POST", "/api/show")
        .with_body(r#"{"thinking":{"values":["high"]}}"#)
        .create();
    let inference = server
        .mock("POST", CHAT)
        .match_body(mockito::Matcher::PartialJson(
            json!({"model":MODEL,"reasoning_effort":"high"}),
        ))
        .with_body(ollama_success_response(r#"{"status":"ok"}"#))
        .create();
    let output = run(&fixture)
        .args(["--output-format", "json"])
        .output()
        .unwrap();
    let value = terminal(&output, "json", "succeeded");
    assert_eq!(
        value["data"]["thinking"]["records"][0]["outcome"]["source"],
        "profile"
    );
    show.assert();
    inference.assert();
}

#[test]
fn direct_text_rejection_keeps_exact_selection_and_fails_once() {
    let mut server = mockito::Server::new();
    let fixture = ollama_fixture(&server.url());
    let (output, body) = capture_chat(
        &mut server,
        run(&fixture).args(["--text-thinking=-Special", "--output-format", "ndjson"]),
        400,
    );
    assert_eq!(body["reasoning_effort"], "-Special");
    let value = terminal(&output, "ndjson", "failed");
    assert_eq!(value["error"]["code"], "provider.invalid_request");
    assert_exact(&value, json!({"mode":"choice","value":"-Special"}));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-rejection-detail"));
}

#[test]
fn direct_text_failure_prompts_a_check_before_manual_retry() {
    let mut server = mockito::Server::new();
    let fixture = ollama_fixture(&server.url());
    let (output, _) = capture_chat(
        &mut server,
        run(&fixture).args(["--text-thinking", "high"]),
        503,
    );
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("processed or billed"), "{message}");
    assert!(!message.contains("private-rejection-detail"));
}

#[test]
fn direct_text_policy_checks_exact_value_instead_of_saved_high_before_contact() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let fixture = ollama_fixture(&format!("http://{}", listener.local_addr().unwrap()));
    let policy = json!({"version":1,"allowed":[{
        "profile":"fixture","request_kind":"text","model":{"kind":"named","value":MODEL},
        "thinking":{"mode":"choice","value":"high"}
    }],"limits":{"max_runtime_secs":30,"max_output_tokens":100,"max_agent_depth":2}});
    for value in ["default", "low"] {
        let output = run(&fixture)
            .args(["--text-thinking", value, "--output-format", "json"])
            .env("CARGO_AI_EXECUTION_POLICY_V1", policy.to_string())
            .output()
            .unwrap();
        let denied = terminal(&output, "json", "failed");
        assert_eq!(denied["error"]["code"], "action.execution_selection_denied");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn direct_text_typesafe_rejects_unsendable_controls_and_accepts_manual_default() {
    let fixture = Fixture::new();
    let mut server = mockito::Server::new();
    let mut definition: Value = serde_json::from_str(definition_json()).unwrap();
    definition["agent_schema"]["properties"]["status"] =
        json!({"type":"string","enum":["ok","failed"],"description":"What is the status?"});
    fs::write(&fixture.definition, definition.to_string()).unwrap();
    let profile = format!(
        "secret_store='file'
[[profile]]
name='fixture'
server='typesafe'
model='saved'
url='{}/v1/systemone'
auth_mode='api_key'
token='synthetic-typesafe-token'",
        server.url()
    );
    fs::write(fixture.home.join("config.toml"), profile).unwrap();
    let blocked = server.mock("POST", "/v1/systemone").expect(0).create();
    for value in ["high", "off"] {
        let output = run(&fixture)
            .args(["--text-thinking", value, "--output-format", "json"])
            .output()
            .unwrap();
        let failure = terminal(&output, "json", "failed");
        assert_eq!(failure["error"]["code"], "runtime.unsupported_thinking");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("synthetic-typesafe-token"));
    }
    blocked.assert();
    blocked.remove();
    // Echoing the colon in the request ID would violate TypeSafe's response ID syntax.
    let response = json!({
        "model":"jev-1.13.0",
        "answers":{"status":{"type":"choice","choice":"ok"}},
        "usage":{"input_tokens":3,"output_tokens":1}
    });
    let accepted = server
        .mock("POST", "/v1/systemone")
        .match_request(|request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            body["model"] == MODEL
                && body["questions"]["status"]["type"] == "choice"
                && body.get("reasoning_effort").is_none()
                && body.get("thinking").is_none()
        })
        .with_body(response.to_string())
        .create();
    let output = run(&fixture)
        .args(["--text-thinking", "default", "--output-format", "json"])
        .output()
        .unwrap();
    assert_exact(
        &terminal(&output, "json", "succeeded"),
        json!({"mode":"provider_default"}),
    );
    accepted.assert();
}

#[test]
fn direct_text_selection_stops_at_root_before_media_and_child_actions() {
    let fixture = Fixture::new();
    let mut responses = media_responses(MEDIA_TRANSCRIPT, true);
    responses.insert(
        0,
        MediaResponse {
            path: CHAT,
            content_type: "application/json",
            body: openai_success_response(r#"{"status":"ok"}"#).into_bytes(),
        },
    );
    let mock = MediaServer::new(responses);
    configure_media_fixture(&fixture, &mock.url);
    let mut definition: Value =
        serde_json::from_slice(&fs::read(&fixture.definition).unwrap()).unwrap();
    let root: Value = serde_json::from_str(definition_json()).unwrap();
    definition["inputs"] = root["inputs"].clone();
    definition["agent_schema"]["properties"] = root["agent_schema"]["properties"].clone();
    definition["actions"][0]["run"][0]
        .as_object_mut()
        .unwrap()
        .remove("thinking");
    definition_validation::validate_definition(&definition).unwrap();
    fs::write(&fixture.definition, definition.to_string()).unwrap();

    let output = media_command(&fixture, env!("CARGO_BIN_EXE_cargo-ai"))
        .args(["--no-update-check", "run", "--config"])
        .arg(&fixture.definition)
        .args([
            "--profile",
            "media-child",
            "--model",
            MODEL,
            "--text-thinking",
            "RootOnly",
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    let value = terminal(&output, "json", "succeeded");
    let requests = mock.finish();
    let root: Value = serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(root["model"], MODEL);
    assert_eq!(root["reasoning_effort"], "RootOnly");
    assert_media_chain(&fixture, &output, &requests[1..]);
    assert!(requests[1..]
        .iter()
        .all(|request| !request.contains("RootOnly")));
    assert_exact(&value, json!({"mode":"choice","value":"RootOnly"}));
    let thinking = &value["data"]["thinking"]["records"];
    assert_eq!(thinking[1]["outcome"]["requested"], Value::Null);
    assert_eq!(thinking[2]["outcome"]["source"], "step");
}
