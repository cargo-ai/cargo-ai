# Model Providers

[Documentation home](../README.md) · [Public README](../../README.md)

Cargo AI uses connection profiles to keep provider, model, endpoint, and
authentication choices outside agent definitions. The person running an agent
selects the profile; the authoring assistant does not select the runtime
provider.

**Test coverage** · Cargo AI supports [Mistral](./mistral.md#test-coverage). The final 0.6.1 checks cover it offline and exclude it from live testing.

## Choose A Provider

| Provider guide | `--server` | Default inference transport | Authentication | Cargo AI input support |
| --- | --- | --- | --- | --- |
| [OpenAI](./openai.md) | `openai` | API key: `https://api.openai.com/v1/chat/completions`; account session: `https://chatgpt.com/backend-api/codex/responses` | `api_key` or OpenAI-only `openai_account` | text, client-fetched URL text, images, files |
| [Anthropic](./anthropic.md) | `anthropic` | `https://api.anthropic.com/v1/messages` | required `api_key` | text, client-fetched URL text, images; no direct files |
| [Google Gemini](./gemini.md) | `gemini` | `https://generativelanguage.googleapis.com/v1beta/interactions` | required `api_key` | text, client-fetched URL text, images; no direct files |
| [xAI](./xai.md) | `xai` | `https://api.x.ai/v1/responses` | required `api_key` | text and client-fetched URL text only |
| [TypeSafe Jev](./typesafe.md) | `typesafe` | `https://api.typesafe.ai/v1/systemone` | required `api_key` | text and client-fetched URL text only |
| [Mistral API](./mistral.md) | `mistral` | `https://api.mistral.ai/v1/chat/completions` | required `api_key` | text and client-fetched URL text only |
| [Ollama](./ollama.md) | `ollama` | `http://localhost:11434/v1/chat/completions` | none for the normal local server; optional `api_key` for compatible deployments | text, client-fetched URL text, images, and forwarded files, subject to model/endpoint support |

All seven provider identities support interpreted and hatched agents and
normalized usage when the provider reports token counters. TypeSafe translates
its supported flat enum/rubric schema to Choice/Score questions; general
providers use JSON-schema-directed output. Compatible wire formats do not collapse provider identity:
diagnostics and usage continue to report `mistral`, `ollama`, or `xai` as
selected.

Media actions use a compatible step profile and the provider's native route; text wire compatibility does not imply media support.

| Provider | `generate_image` | `generate_audio` speech | `transcribe_audio` |
| --- | --- | --- | --- |
| OpenAI API key | image generation and reference edits | WAV or MP3 | WAV or MP3 source |
| OpenAI account | Responses image tool | unsupported | unsupported |
| Gemini API key | JPEG output; up to four PNG/JPEG references | WAV | WAV or MP3 source |
| Mistral API key | PNG via image tool; no references | WAV or MP3; existing saved voice ID required | WAV or MP3 source |
| xAI API key | JPEG output; up to five PNG/JPEG references | WAV or MP3; fixed service with no step model | WAV or MP3 source |
| Ollama | experimental PNG output without references | unsupported | unsupported |
| Anthropic, TypeSafe | unsupported | unsupported | unsupported |

Media actions require a compatible model and API project with access to the selected capability. Mistral image generation and speech remain unverified; its transcription route has been exercised. Existing OpenAI and Ollama image behavior is unchanged.

New image adapters cap each reference at 10 MiB, all references at 20 MiB, and returned image bytes at 20 MiB. Transcription source files are limited to 10 MiB. Unsupported formats, providers, account transports, and models fail explicitly. A parent may select a different saved step profile for a media action. See [Actions and child agents](../actions-and-child-agents.md) for audio path and capture behavior.

## Create A Profile

Every profile needs a name, exact provider identity, and model identifier:

```bash
cargo ai profile add PROFILE_NAME \
  --server PROVIDER_NAME \
  --model MODEL_ID
```

Provider pages give complete commands, including the required auth mode and any
useful output-token setting. `--url` replaces the default with a complete
endpoint URL; the selected adapter still expects its documented protocol. For
example, an Anthropic custom URL must implement Messages, not an
OpenAI-compatible facade.

Cargo AI can optionally [discover a connection’s live model catalog](../machine-interface.md#models), with exact IDs and honest coverage. Listing does not prove invocation access. Cargo AI does not silently substitute a
model. Choose a current model that the selected provider account, project,
workspace, or local Ollama installation can access.

OpenAI account discovery supports an existing file-backed commercial Codex
session on the default endpoint. It lists picker-visible exact IDs without
login/refresh/cache writes; profiles follow the current shared Codex session.
Unsupported account storage/routing retains manual selection. See the
[OpenAI guide](openai.md#option-1-openai-account-session) for the supported boundary.

## Store API Keys Safely

Create the profile first. A native client should start `cargo-ai` directly with arguments `profile`, `set`, `PROFILE_NAME`, `--stdin`, write the key from its secure entry field to the child's stdin pipe, and close the pipe to signal EOF. Wait for completion. Do not put real keys in shell commands/history, process arguments, agent JSON, logs, examples, or source control. Terminal stdin is rejected; this mode does not prompt.

The raw input limit is **16,384 bytes**, including trailing newline bytes. Cargo AI reads through EOF, failing as soon as the limit is exceeded, removes trailing CR/LF, and trims surrounding spaces/tabs. It rejects empty content, embedded CR/LF, NUL, and invalid UTF-8 before writing credentials. No newline, LF, and CRLF are accepted.

`--token`, `--stdin`, `--env`, and `--clear-token` remain mutually exclusive. The non-stdin interfaces remain available for compatibility; prefer the direct stdin pipe for native secret entry. Successful completion follows credential and metadata persistence; a storage/configuration failure exits nonzero and does not claim completion. A failed metadata write can leave a credential already stored, so resolve the local storage problem before repeating setup.

Use the same `CARGO_AI_HOME` and supported credential-storage configuration for profile creation, token storage, and later runs. Cargo AI uses its existing credential backend; stdin does not select a different store. See [Cargo AI Home](../cargo-ai-home.md) for the local-state boundary.

Inspect and select saved profiles without resupplying provider credentials:

```bash
cargo ai profile list
cargo ai profile show PROFILE_NAME
cargo ai profile set PROFILE_NAME --default
cargo ai run ./my_agent.json --profile PROFILE_NAME
```

Authoring-host access, runtime-provider access, and optional Cargo AI hosting are separate. Access to the assistant that authors an agent does not automatically provide provider credentials for the resulting CLI. A Cargo AI hosted account is not required for local execution and does not supply runtime-provider credentials.

## Thinking Selection

### List models or run directly

```sh
cargo ai models list --profile work
cargo ai run agent.json --profile work --model model-b --text-thinking high
cargo ai run agent.json --profile work --model model-b --text-thinking default
```

Replace `work` and `model-b` with your profile and model ID. List shows the connection's models and any reported Thinking levels. You can skip it and type a model ID yourself. A model can work even when List shows no levels. Choose a level for this particular connection, model and operation.

For one direct text request, `--text-thinking high` asks for exactly `high`. Use `default` to omit Thinking even over a saved level. The provider can still reason. Leaving out the flag keeps your usual settings. A refusal ends this attempt. Core never retries or follows redirects for this option. The choice can affect latency, cost and remaining output tokens. Later actions and children keep their own settings.

Use `on` or `off` for Ollama switches. To send a literal reserved name, use `choice:on`, `choice:off` or `choice:default`. Double an initial `choice:` to send it literally. See the [direct request contract](../machine-interface.md#direct-text-requests) for requirements and app integration.

### Saved and ordinary invocation settings

For optional support details and settings that allow fallback, use these commands.

```bash
cargo ai models thinking --profile PROFILE_NAME --model MODEL_ID --output-format json
cargo ai profile set PROFILE_NAME --thinking VALUE
cargo ai run ./my_agent.json --profile PROFILE_NAME --thinking VALUE
cargo ai profile set PROFILE_NAME --thinking-provider-default
cargo ai profile set PROFILE_NAME --clear-thinking
```

`models thinking` uses the same saved-profile or explicit server/auth connection selectors as `models list`, plus required `--model`. Draft API keys use closed stdin. The result distinguishes `configurable`, `unsupported` and `unknown`; configurable choices contain exact `value` strings and optional descriptions/default metadata. It describes text-request support, not media support or invocation access. Inspect the installed [machine capabilities](../machine-interface.md) before using these flags.

`profile add` also accepts `--thinking VALUE` or `--thinking-provider-default`. Adding without either leaves thinking unset. Profile changes are local: they preserve the selected choice when model, server, URL or authentication changes, and do not discover or invoke a model. Show/list expose the stored selection. One `profile set` call updates one field; use separate calls to change the connection and its selection.

An unset selection inherits. Invocation thinking overrides profile thinking independently of `--model`. Explicit provider default stops inheritance and omits the provider parameter; `--clear-thinking` removes the local profile override. Provider default is distinct from a provider's literal `none`, `off` or `default` choice. Choices are opaque and exact, with no universal ordering or nearest-level substitution.

With these ordinary settings, Cargo AI applies a qualified supported choice. If `max` is unavailable, the control is unsupported, or applicability is unknown, it omits the override and explains provider-default fallback while keeping the stored choice. Missing or malformed enumeration is unknown; it does not invalidate support established by the qualified adapter. Default execution does not require thinking discovery. Unrelated authentication, input and provider failures keep their existing behavior. A setting promises no quality, latency, cost or hidden-reasoning disclosure.

Media steps use step thinking, then step-profile thinking, then invocation thinking, after selecting their actual model and endpoint. Child steps forward only an explicit step setting and require a passive runtime declaration; see [action thinking](../actions-and-child-agents.md#thinking-overrides). Action fields require definition revision `2026-10-01.r1`. Existing standalone agents must be rebuilt with a supporting CLI to acquire the flags/resolver; local source support does not establish released or hosted availability.

## Profile Temperature

Temperature is an optional profile setting for text and image-analysis requests:

```bash
cargo ai profile set PROFILE_NAME --temperature 0
cargo ai profile show PROFILE_NAME
cargo ai profile set PROFILE_NAME --clear-temperature
```

You can also pass `--temperature` to `profile add`. An unset temperature sends no
sampling override and uses the provider/model default. This also applies to
existing profiles without this setting: earlier versions forced zero for some
models and one for others. Explicit zero is different from unset.

Explicit temperature is supported by the OpenAI API-key Chat Completions path
and OpenAI-compatible transports (Mistral and Ollama). Values must be finite and
nonnegative; the selected provider/model determines its supported range. Cargo AI
reports unsupported settings rather than silently dropping them or changing the
model. Other text transports, including OpenAI account sessions, currently require
temperature to remain unset. This setting does not configure image generation.

For models that do not accept sampling overrides, leave temperature unset.
Temperature does not select reasoning effort or guarantee identical output.

## Strict Output And Failure Behavior

Cargo AI translates the authored return contract for the selected provider and
validates returned output locally before actions run. TypeSafe supports flat
Choice/Score fields. On general providers, optional rubric metadata becomes
ordered descriptive instructions and numeric bounds remain in the schema;
definitions without rubric retain their existing request representation. Provider-specific schema
limits are surfaced as errors. Cargo AI does not remove constraints, change
models, switch providers, retry through another transport, or run downstream
actions after malformed or schema-invalid output.

The provider qualification lanes exercise representative integrations and
these failure boundaries. They are not a model allowlist or certification of
every model/schema combination. Model selection and access remain
operator-controlled.

## Related Documentation

- [Build and run your first agent](../getting-started.md)
- [Define inputs and structured output](../agent-definitions.md)
- [Use actions and step-level profiles](../actions-and-child-agents.md)
- [Troubleshoot provider failures](../troubleshooting.md)
- [Testing and Product Qualification](../testing-and-release-qualification.md)
- [Documentation home](../README.md)
- [Public README](../../README.md)


### Native role exact choices

Native role runtime7 uses provider reasoning metadata as suggestions, not an allowlist. Retain selected High or a custom case-sensitive `{mode:"choice",value:"Custom-Attempt"}` even when metadata is missing. Exact policy must permit it; native execution attempts that same value on an implemented wire control, or fails explicitly if the adapter cannot serialize it. Provider default omits reasoning. Operation support remains honest informational evidence, separate from native permission and invocation access. No native metadata-driven default fallback or execution-time catalog lookup occurs. Earlier non-native fallback and Boolean guidance below describes legacy execution; native Boolean attempts require the implemented Ollama text mapping. See [native selection policy](../machine-payloads.md#informational-native-selection-policy) for negotiated runtime semantics.

### Boolean thinking controls

The shared `--thinking on` / `--thinking off` selection recognizes only these Boolean aliases case-insensitively. Other values remain exact provider names. Use `--thinking-choice on` to request a literal named choice instead; tagged action/profile values `{"mode":"choice","value":"on"}` also remain literal. Actions use `{"mode":"on"}` or `{"mode":"off"}` in revision `2026-10-01.r1`. All forms use the same inheritance, explicit Provider default reset and fallback rules.

Discovery's optional `thinking.toggle` contains qualified Boolean `values` and an optional `default`; named `choices` and `default` remain separate. Missing toggle metadata does not prove either Boolean is available. On does not imply High, and Off does not imply Low. With ordinary invocation flags, unsupported or unknown selections use provider default with the requested setting and reason in human/machine outcomes. Named-only adapters do not advertise independent toggles without authoritative model/endpoint evidence.

For Ollama switches, the compatible Chat request uses `reasoning_effort: "medium"` for true and `"none"` for false. Ordinary flags require an advertised value. Direct `--text-thinking on` or `--text-thinking off` attempts that mapping without checking discovery. The model may refuse it. Named levels remain distinct from switches. Missing metadata leaves support unknown.

Passive runtime declaration revision2 adds On/Off and `--thinking-choice`. Revision1 children still accept exact named/default forwarding using their original flags; they receive no Boolean override. Revision2 children use the exact-choice flag for literal names. Opaque children remain unverified. Rebuild generated applications to obtain the new behavior.
