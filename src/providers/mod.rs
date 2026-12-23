//! Internal provider/runtime boundaries for the CLI binary.
//!
//! These modules are implementation details for `cargo-ai` command execution.
//! They are intentionally kept out of a public SDK contract.
pub(crate) mod account_discovery;
mod anthropic;
mod compatibility;
pub(crate) mod error;
mod gemini;
mod image;
mod media;
mod ollama;
mod openai;
pub(crate) mod operation_metadata;
#[cfg(test)]
pub(crate) use openai::native_account_test_endpoint;
mod openai_compatible;
pub(crate) mod runtime;
pub(crate) mod thinking;
pub(crate) mod thinking_image;
pub(crate) mod thinking_metadata;
mod typesafe;
mod xai;

pub(crate) use compatibility::validate_provider_compatibility;

pub(crate) use error::{
    provider_error_messages, provider_url_origin, validate_provider_content_parts,
    validate_provider_request, AuthenticationPolicy, ProviderError, ProviderErrorKind,
    ProviderKind,
};
pub(crate) use image::send_image_request_with_account_context;
pub(crate) use media::{
    send_speech_request, send_transcription_request, valid_mp3, ProviderSpeechRequest,
    ProviderTranscriptionRequest,
};
pub(crate) use runtime::{
    load_image_reference, load_image_reference_with_limit,
    resolve_inputs as resolve_provider_inputs, Cargo as AgentCargo, ImageReference,
    ProviderTextRequest, ProviderUsage, ValidatedResponse,
};

#[cfg(test)]
pub(crate) async fn send_text_request(
    provider: ProviderKind,
    url: &str,
    request: ProviderTextRequest<'_>,
) -> Result<runtime::ProviderTextResponse, ProviderError> {
    send_text_request_with_account_context(provider, url, request, None).await
}

pub(crate) async fn send_text_request_with_account_context(
    provider: ProviderKind,
    url: &str,
    request: ProviderTextRequest<'_>,
    account_id: Option<&str>,
) -> Result<runtime::ProviderTextResponse, ProviderError> {
    dispatch_text(provider, url, request, account_id, TextTransport::Standard).await
}

pub(crate) async fn send_direct_text_request(
    provider: ProviderKind,
    url: &str,
    request: ProviderTextRequest<'_>,
    account_id: Option<&str>,
) -> Result<runtime::ProviderTextResponse, ProviderError> {
    dispatch_text(
        provider,
        url,
        request,
        account_id,
        TextTransport::SingleAttempt,
    )
    .await
    .map_err(ProviderError::for_direct_text)
}

// Explicit provider default and inherited settings can produce identical payloads.
// Keep the attempt policy independent of the serialized thinking field.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextTransport {
    Standard,
    SingleAttempt,
}

impl TextTransport {
    fn builder(self, timeout_in_sec: u64) -> reqwest::ClientBuilder {
        let builder =
            reqwest::ClientBuilder::new().timeout(std::time::Duration::from_secs(timeout_in_sec));
        match self {
            Self::Standard => builder,
            Self::SingleAttempt => builder
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never()),
        }
    }

    fn client(
        self,
        provider: ProviderKind,
        timeout_in_sec: u64,
    ) -> Result<reqwest::Client, ProviderError> {
        self.builder(timeout_in_sec)
            .build()
            .map_err(|error| ProviderError::from_reqwest(provider, error))
    }

    fn check_redirect(
        self,
        provider: ProviderKind,
        response: &reqwest::Response,
    ) -> Result<(), ProviderError> {
        if self == Self::SingleAttempt && response.status().is_redirection() {
            return Err(ProviderError::from_http_status(
                provider,
                response.status(),
                "",
            ));
        }
        Ok(())
    }
}

async fn dispatch_text(
    provider: ProviderKind,
    url: &str,
    request: ProviderTextRequest<'_>,
    account_id: Option<&str>,
    transport: TextTransport,
) -> Result<runtime::ProviderTextResponse, ProviderError> {
    let mut modalities = vec!["text"];
    for part in request.content_parts {
        match part {
            runtime::ContentPart::Image { .. } => {
                if !modalities.contains(&"image") {
                    modalities.push("image")
                }
            }
            runtime::ContentPart::File { .. } => modalities.push("file"),
            _ => {}
        }
    }
    let permit = crate::role_runtime::admit_provider(
        provider,
        url,
        request.token,
        account_id,
        request.model,
        crate::execution_policy::RequestKind::Text,
        &modalities,
        true,
        crate::role_runtime::provider_settings(request.thinking, request.temperature),
    )
    .await
    .map_err(|_| {
        ProviderError::invalid_request(
            provider,
            "Native role context or authorization rejected this request.",
        )
    })?;
    let result = send_text_request_admitted(provider, url, request, account_id, transport).await;
    crate::role_runtime::settle_provider(permit, &result);
    result
}

async fn send_text_request_admitted(
    provider: ProviderKind,
    url: &str,
    request: ProviderTextRequest<'_>,
    account_id: Option<&str>,
    transport: TextTransport,
) -> Result<runtime::ProviderTextResponse, ProviderError> {
    if provider == ProviderKind::TypeSafe {
        if transport == TextTransport::SingleAttempt && request.thinking.is_some() {
            return Err(ProviderError::invalid_request(
                provider,
                "TypeSafe text requests support only provider default thinking.",
            ));
        }
        if crate::role_runtime::current().is_some() && request.thinking.is_some() {
            return Err(ProviderError::invalid_request(
                provider,
                "The TypeSafe text adapter cannot serialize an exact native reasoning choice; use provider default or an implemented transport.",
            ));
        }
        return typesafe::send_request(transport, url, request).await;
    }
    let wire_schema = if request.rubric_enabled {
        compatibility::general_provider_schema(request.response_schema)
    } else {
        std::borrow::Cow::Borrowed(request.response_schema)
    };
    let request = ProviderTextRequest {
        response_schema: wire_schema.as_ref(),
        ..request
    };
    if let Some(temperature) = request.temperature {
        if !temperature.is_finite() || temperature < 0.0 {
            return Err(ProviderError::invalid_request(
                provider,
                "temperature must be finite and nonnegative",
            ));
        }
        if !matches!(
            provider.transport(),
            error::ProviderTransport::OpenAiNative | error::ProviderTransport::OpenAiCompatibleChat
        ) {
            return Err(ProviderError::invalid_request(provider, "Explicit profile temperature is unsupported by this transport; clear it with `profile set <name> --clear-temperature`."));
        }
    }
    match provider.transport() {
        error::ProviderTransport::TypeSafeSystemOne => {
            unreachable!("TypeSafe is dispatched before JSON Schema preparation")
        }
        error::ProviderTransport::AnthropicMessages => {
            anthropic::send_request_with_thinking(
                transport,
                url,
                request.model,
                request.content_parts,
                request.timeout_in_sec,
                request.token,
                request.response_schema,
                request.max_output_tokens,
                request.thinking,
            )
            .await
        }
        error::ProviderTransport::GeminiInteractions => {
            gemini::send_request_with_thinking(
                transport,
                url,
                request.model,
                request.content_parts,
                request.timeout_in_sec,
                request.token,
                request.response_schema,
                request.max_output_tokens,
                request.thinking,
            )
            .await
        }
        error::ProviderTransport::OpenAiCompatibleChat => {
            openai_compatible::send_request_with_thinking(
                transport,
                provider,
                url,
                request.model,
                request.content_parts,
                request.timeout_in_sec,
                request.token,
                request.response_schema,
                request.max_output_tokens,
                request.temperature,
                request.thinking,
            )
            .await
        }
        error::ProviderTransport::OpenAiNative => {
            let mut schema = request.response_schema.clone();
            if let Some(object) = schema.as_object_mut() {
                object.insert(
                    "additionalProperties".to_string(),
                    serde_json::Value::Bool(false),
                );
            }
            let response_format = serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "Output",
                    "schema": schema,
                    "strict": true
                }
            });
            openai::send_request_with_account_context(
                transport,
                &url.to_string(),
                &request.model.to_string(),
                request.content_parts,
                request.timeout_in_sec,
                &request.token.to_string(),
                response_format,
                request.temperature,
                account_id,
                request.thinking,
                request.max_output_tokens,
            )
            .await
        }
        error::ProviderTransport::XaiResponses => {
            xai::send_request_with_thinking(
                transport,
                url,
                request.model,
                request.content_parts,
                request.timeout_in_sec,
                request.token,
                request.response_schema,
                request.max_output_tokens,
                request.thinking,
            )
            .await
        }
    }
}

#[cfg(test)]
mod direct_text_transport_tests {
    use super::*;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    const ACCOUNT: &str = "/native";
    const ROUTES: &[(ProviderKind, &str, &str)] = &[
        (ProviderKind::Anthropic, "/", "/output_config/effort"),
        (
            ProviderKind::Gemini,
            "/",
            "/generation_config/thinking_level",
        ),
        (ProviderKind::Mistral, "/", "/reasoning_effort"),
        (ProviderKind::Ollama, "/", "/reasoning_effort"),
        (ProviderKind::Xai, "/", "/reasoning/effort"),
        (ProviderKind::OpenAi, "/", "/reasoning_effort"),
        (ProviderKind::OpenAi, ACCOUNT, "/reasoning/effort"),
        (
            ProviderKind::OpenAi,
            "/chatgpt.com/backend-api/codex/responses",
            "/reasoning/effort",
        ),
        (ProviderKind::TypeSafe, "/", "/reasoning_effort"),
    ];

    async fn request(
        provider: ProviderKind,
        endpoint: String,
        thinking: Option<&str>,
        direct: bool,
    ) -> ProviderError {
        let native = endpoint.ends_with(ACCOUNT);
        let _guard = native.then(|| native_account_test_endpoint(endpoint.clone()));
        let url = if native {
            "https://chatgpt.com/backend-api/codex/responses"
        } else {
            &endpoint
        };
        let account = native.then_some("private-account");
        let request = ProviderTextRequest {
            model: "unlisted",
            content_parts: &[runtime::ContentPart::Text("private-prompt".into())],
            timeout_in_sec: 5,
            token: "private-token",
            response_schema: &json!({"type":"object","properties":{"answer":{"type":"string","enum":["a","b"],"description":"Choose"}},"required":["answer"],"additionalProperties":false}),
            max_output_tokens: None,
            temperature: None,
            thinking,
            rubric_enabled: false,
        };
        let result = if direct {
            send_direct_text_request(provider, url, request, account).await
        } else {
            send_text_request_with_account_context(provider, url, request, account).await
        };
        let error = result.unwrap_err();
        assert!(!format!("{error:?}").contains("private-"));
        error
    }

    #[tokio::test]
    async fn named_and_default_refuse_redirects_and_preserve_ordinary_transport() {
        for &(provider, path, _) in ROUTES {
            for (direct, thinking) in [(true, Some("high")), (true, None), (false, None)] {
                let blocked = provider == ProviderKind::TypeSafe && thinking.is_some();
                let follows = !direct && path != ACCOUNT;
                for status in [307, 308] {
                    let mut server = mockito::Server::new_async().await;
                    let source = server
                        .mock("POST", path)
                        .with_status(status)
                        .with_header("location", "/private-destination")
                        .with_header("x-request-id", "private-redirect")
                        .with_body(r#"{"error":{"message":"private-body"}}"#)
                        .expect(usize::from(!blocked))
                        .create_async()
                        .await;
                    let target = server
                        .mock("POST", "/private-destination")
                        .with_status(401)
                        .expect(usize::from(follows))
                        .create_async()
                        .await;
                    let get = server
                        .mock("GET", "/private-destination")
                        .expect(0)
                        .create_async()
                        .await;
                    let error = request(
                        provider,
                        format!("{}{path}", server.url()),
                        thinking,
                        direct,
                    )
                    .await;
                    if blocked {
                        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
                        assert!(error.message().contains("TypeSafe"));
                    } else if follows {
                        assert_eq!(error.kind(), ProviderErrorKind::Unauthorized);
                    } else {
                        assert!(
                            error.message().contains("refused a redirect"),
                            "{provider:?} {path}: {error}"
                        );
                    }
                    source.assert_async().await;
                    target.assert_async().await;
                    get.assert_async().await;
                }
            }
        }
    }

    // Read the complete request, then close the connection without a response.
    async fn receive_and_drop(listener: &tokio::net::TcpListener) -> Value {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn disconnect_after_complete_text_request_never_replays() {
        for &(provider, path, field) in ROUTES {
            for thinking in [None, Some("custom-level")] {
                if provider == ProviderKind::TypeSafe && thinking.is_some() {
                    continue;
                }
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}{path}", listener.local_addr().unwrap());
                let send = request(provider, endpoint, thinking, true);
                tokio::pin!(send);
                let body = tokio::select! {
                    body = receive_and_drop(&listener) => body,
                    error = &mut send => panic!("Failed before receiving {provider:?} {path}: {error}"),
                };
                assert_eq!(body["model"], "unlisted");
                assert_eq!(body.pointer(field), thinking.map(Value::from).as_ref());
                if provider == ProviderKind::Anthropic {
                    assert_eq!(body["max_tokens"], 4096);
                    assert!(body.get("thinking").is_none());
                }
                tokio::select! {
                    _ = listener.accept() => panic!("Replayed {provider:?} {path}"),
                    error = &mut send => assert_ne!(error.kind(), ProviderErrorKind::Timeout),
                }
            }
        }
    }

    #[tokio::test]
    async fn decoder_and_stream_failures_keep_usage_without_echoing_details() {
        for &(provider, path, _) in ROUTES {
            let mut server = mockito::Server::new_async().await;
            let payload = json!({
                "type": "error", "error": {"message": "private-prompt"},
                "content": "private-prompt", "steps": "private-prompt",
                "output": "private-prompt", "choices": "private-prompt",
                "usage": {"input_tokens": 7}
            });
            let body = if path == ACCOUNT || path.ends_with("/responses") {
                format!("data: {payload}\n\n")
            } else {
                payload.to_string()
            };
            let source = server
                .mock("POST", path)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let error = request(provider, format!("{}{path}", server.url()), None, true).await;
            assert_eq!(error.kind(), ProviderErrorKind::InvalidResponse);
            assert_eq!(error.usage.unwrap().input_tokens, Some(7));
            source.assert_async().await;
        }
    }

    #[tokio::test]
    async fn provider_refusal_retains_status_without_untrusted_details() {
        for &(provider, path, _) in ROUTES {
            let mut server = mockito::Server::new_async().await;
            let source = server
                .mock("POST", path)
                .with_status(400)
                .with_header("x-request-id", "safe-request-id")
                .with_body(r#"{"error":{"message":"private-prompt"}}"#)
                .expect(1)
                .create_async()
                .await;
            let error = request(provider, format!("{}{path}", server.url()), None, true).await;
            assert_eq!(error.http_status(), Some(400));
            assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
            assert_eq!(
                error.provider_request_id.as_deref(),
                Some("safe-request-id")
            );
            source.assert_async().await;
        }
    }
}

#[cfg(test)]
mod temperature_tests {
    use super::*;
    #[tokio::test]
    async fn temperature_unsupported_transports_fail_before_network() {
        for (provider, url) in [
            (ProviderKind::Anthropic, "http://unused.invalid"),
            (ProviderKind::Gemini, "http://unused.invalid"),
            (ProviderKind::Xai, "http://unused.invalid"),
            (
                ProviderKind::OpenAi,
                "https://chatgpt.com/backend-api/codex",
            ),
        ] {
            let error = send_text_request(
                provider,
                url,
                ProviderTextRequest {
                    model: "example",
                    content_parts: &[],
                    timeout_in_sec: 1,
                    token: "",
                    response_schema: &serde_json::json!({}),
                    max_output_tokens: None,
                    temperature: Some(0.0),
                    thinking: None,
                    rubric_enabled: false,
                },
            )
            .await
            .unwrap_err();
            assert!(error.message().contains("temperature is unsupported"));
        }
    }

    #[tokio::test]
    async fn rubric_wire_adaptation_is_version_gated_for_general_providers() {
        let mut server = mockito::Server::new_async().await;
        let schema = serde_json::json!({"type":"object","properties":{"n":{
            "type":"number","minimum":0,"maximum":100,"description":"Urgency?","rubric":["Routine","Critical"]
        }},"required":["n"],"additionalProperties":false});
        for enabled in [false, true] {
            let expected_schema = if enabled {
                compatibility::general_provider_schema(&schema).into_owned()
            } else {
                schema.clone()
            };
            let mock = server.mock("POST", "/v1/chat/completions")
                .match_body(mockito::Matcher::PartialJson(serde_json::json!({"response_format":{"json_schema":{"schema":expected_schema}}})))
                .with_status(200)
                .with_body(r#"{"choices":[{"message":{"content":"{\"n\":50}"}}]}"#)
                .create_async().await;
            let response = send_text_request(
                ProviderKind::Mistral,
                &format!("{}/v1/chat/completions", server.url()),
                ProviderTextRequest {
                    model: "mistral-test",
                    content_parts: &[],
                    timeout_in_sec: 5,
                    token: "test-token",
                    response_schema: &schema,
                    rubric_enabled: enabled,
                    max_output_tokens: None,
                    temperature: None,
                    thinking: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(response.text, "{\"n\":50}");
            assert_eq!(response.resolved_model, None);
            mock.assert_async().await;
        }
    }
}

#[cfg(test)]
mod usage_retention_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn every_adapter_retains_usage_when_response_output_is_invalid() {
        let schema = json!({"type":"object","properties":{"answer":{"type":"string","enum":["a","b"],"description":"Choose one"}},"required":["answer"],"additionalProperties":false});
        for provider in [
            ProviderKind::Anthropic,
            ProviderKind::Gemini,
            ProviderKind::Mistral,
            ProviderKind::Ollama,
            ProviderKind::OpenAi,
            ProviderKind::TypeSafe,
            ProviderKind::Xai,
        ] {
            let mut server = mockito::Server::new_async().await;
            let mock = server.mock("POST", "/")
                .with_status(200).with_header("x-request-id", "fixture-request")
                .with_body(json!({"model":"resolved-model","content":[],"steps":[],"output":[],"choices":[],"answers":{},
                    "usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9,"prompt_tokens":7,"completion_tokens":2,"total_input_tokens":7,"total_output_tokens":2}}).to_string())
                .create_async().await;
            let error = send_text_request(
                provider,
                &server.url(),
                ProviderTextRequest {
                    rubric_enabled: true,
                    model: "requested-model",
                    content_parts: &[runtime::ContentPart::Text("fixture".into())],
                    timeout_in_sec: 5,
                    token: "fixture-token",
                    response_schema: &schema,
                    max_output_tokens: None,
                    temperature: None,
                    thinking: None,
                },
            )
            .await
            .expect_err("invalid output must remain a failure");
            mock.assert_async().await;
            assert_eq!(
                error.usage.as_ref().and_then(|usage| usage.input_tokens),
                Some(7),
                "{provider:?}"
            );
            assert_eq!(
                error.usage.as_ref().and_then(|usage| usage.output_tokens),
                Some(2),
                "{provider:?}"
            );
            assert_eq!(
                error.resolved_model.as_deref(),
                Some("resolved-model"),
                "{provider:?}"
            );
            assert_eq!(
                error.provider_request_id.as_deref(),
                Some("fixture-request"),
                "{provider:?}"
            );
        }
    }
}
pub(crate) mod discovery;

#[cfg(test)]
mod thinking_request_tests {
    use super::*;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn named_choices_map_exactly_and_default_omits_controls() {
        for provider in [
            ProviderKind::OpenAi,
            ProviderKind::Anthropic,
            ProviderKind::Gemini,
            ProviderKind::Mistral,
            ProviderKind::Ollama,
            ProviderKind::Xai,
        ] {
            for thinking in [None, Some("high")] {
                let mut server = mockito::Server::new_async().await;
                let mock = server
                    .mock("POST", "/")
                    .match_request(move |request| {
                        let Ok(value) = serde_json::from_slice::<Value>(request.body().unwrap())
                        else {
                            return false;
                        };
                        let observed = match provider {
                            ProviderKind::OpenAi | ProviderKind::Mistral | ProviderKind::Ollama => {
                                value.get("reasoning_effort")
                            }
                            ProviderKind::Anthropic => value
                                .get("output_config")
                                .and_then(|value| value.get("effort")),
                            ProviderKind::Gemini => value
                                .get("generation_config")
                                .and_then(|value| value.get("thinking_level")),
                            ProviderKind::Xai => {
                                value.get("reasoning").and_then(|value| value.get("effort"))
                            }
                            _ => unreachable!(),
                        };
                        let companion = if provider == ProviderKind::Anthropic {
                            value.get("thinking").cloned()
                        } else {
                            None
                        };
                        observed.and_then(Value::as_str) == thinking
                            && (provider != ProviderKind::Anthropic
                                || companion == thinking.map(|_| json!({"type":"adaptive"})))
                    })
                    .with_status(200)
                    .with_body(r#"{"content":[],"steps":[],"output":[],"choices":[],"usage":{}}"#)
                    .create_async()
                    .await;
                // The invalid output is deliberate: request assertions must hold even on failure.
                let _ = send_text_request(provider,&server.url(),ProviderTextRequest {
                    rubric_enabled:false,model:"claude-opus-4-6",content_parts:&[runtime::ContentPart::Text("fixture".into())],timeout_in_sec:5,token:"fixture-token",response_schema:&json!({"type":"object","properties":{},"additionalProperties":false}),max_output_tokens:None,temperature:None,thinking,
                }).await;
                mock.assert_async().await;
            }
        }
    }
    #[tokio::test]
    async fn boolean_thinking_uses_qualified_compatible_payloads_and_omits_unavailable_choice() {
        for (setting, expected) in [
            (thinking::ThinkingSetting::On, Some("medium")),
            (thinking::ThinkingSetting::Off, Some("none")),
            (
                thinking::ThinkingSetting::Choice {
                    value: "high".into(),
                },
                None,
            ),
            (thinking::ThinkingSetting::ProviderDefault, None),
        ] {
            let support = thinking_metadata::ollama_support(
                &json!({"thinking":{"values":[false,true],"default":true}}),
                "fixture",
            );
            let outcome = thinking::resolve(Some(&setting), "run", support);
            assert_eq!(outcome.provider_value(true), expected);
            let mut server = mockito::Server::new_async().await;
            let request = server
                .mock("POST", "/v1/chat/completions")
                .match_request(move |request| {
                    let value: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                    value.get("reasoning_effort").and_then(Value::as_str) == expected
                        && value.get("think").is_none()
                })
                .with_status(200)
                .with_body(r#"{"choices":[{"message":{"content":"{}"}}],"usage":{}}"#)
                .create_async()
                .await;
            let _=send_text_request(ProviderKind::Ollama,&format!("{}/v1/chat/completions",server.url()),ProviderTextRequest {
                rubric_enabled:false,model:"fixture",content_parts:&[runtime::ContentPart::Text("fixture".into())],timeout_in_sec:5,token:"",response_schema:&json!({"type":"object","properties":{},"additionalProperties":false}),max_output_tokens:Some(8192),temperature:None,thinking:outcome.provider_value(true),
            }).await;
            request.assert_async().await;
        }
    }

    #[test]
    fn unavailable_mistral_choice_uses_provider_default_without_substitution() {
        let setting = thinking::ThinkingSetting::Choice {
            value: "max".into(),
        };
        let support = thinking_metadata::adapter_support(
            ProviderKind::Mistral,
            "https://api.mistral.ai/v1/chat/completions",
            "mistral-small-latest",
            thinking_metadata::ThinkingRequestKind::Text,
        );
        assert!(thinking::resolve(Some(&setting), "run", support)
            .applied_choice()
            .is_none());
    }
}
