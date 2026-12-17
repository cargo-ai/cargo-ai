# Cargo AI Start Here

Use this file when a user opens a blank folder and wants help creating their first Cargo AI agent that hatches into a CLI tool.

## Thinking Controls

Model selection works without a thinking setting. When a user requests one, inspect installed capabilities, then query exact choices with `cargo ai models thinking --profile NAME --model MODEL_ID --output-format json`. A profile or invocation may use `--thinking VALUE` or `--thinking-provider-default`; profile set also supports `--clear-thinking`. Choices depend on the model/connection and have no universal ordering. Unavailable choices use provider default with an explanation. See [Thinking Selection](agent-definition-contract.md#thinking-selection) for action revision `2026-10-01.r1`, inheritance, child forwarding and rebuild limits.

## Client Controls

For a package page inside Cargo-AI Desktop, start with [desktop-interfaces.md](desktop-interfaces.md) and its complete [Preview note example](examples/desktop-interface/README.md). These ship the real bridge contract locally; the generic client-action controls example is only illustrative.

When the user wants buttons, native controls or page-free calls to declared agents, use `client-actions.md`. Keep task behavior in agents/coordinators, declare bounded business inputs, and let the client supply authorized execution/settings and verified resources. A schedule is a client policy over the same serialized request. Capability-probe the selected binary before promising support.

## First-Run Goal

Do not start by asking the user to choose between a single agent, an action agent, or a parent/child setup.

Start by asking:

1. What do you want this agent to do?
2. What inputs should it accept?
3. What output fields should it return?
4. Does it need files, local commands, email, or another agent?
5. Near the end: where should it run?
   - on your current machine
   - or portable across macOS, Windows, and Linux

If the runtime exposes the current OS, treat that as a hint for the local-machine option, but still confirm whether the user wants local-only behavior or cross-platform portability.

When files, URLs, or images are involved, also clarify:
- should this content be baked into the JSON as a fixed default?
- or should the caller supply it at runtime with flags such as `--input-file` or `--input-url`?
- for generated images, should any images be passed as `generate_image.reference_images` instead of only as model-facing input context?

When action behavior may vary by invocation, also clarify:
- should the caller gate the action or adjust a threshold at runtime?
- should the caller choose the image model at runtime?
- if yes, prefer top-level `runtime_vars` plus `--run-var` over asking the caller to edit JSON for each run

When the user wants token usage, runtime timing, provider timing, or embedding-friendly accounting:
- use `usage-ledger.md`
- explain default-on local metadata history, `cargo ai usage settings --tracking off`, and optional NDJSON exports with `--usage-log <path>` or `CARGO_AI_USAGE_LOG=<path>`
- do not design a custom logging backend unless the user explicitly wants business logs or a destination-specific tool

When selecting a model provider:
- `anthropic` uses Anthropic's native Messages API and requires an `api_key` profile or explicit token
- `gemini` uses Google's native Interactions API and requires an `api_key` profile or explicit token
- `typesafe` uses hosted Jev with required `api_key` auth; pin an available model such as `jev-1.13.0`. It supports text/URL-text and flat described string enums (Choice) plus explicit bounded rubric numbers (Score); leave temperature and max-output-tokens unset.
- Jev Score uses opt-in `2026-09-19.r1` with 2–10 ordered nonblank rubric levels, inclusive finite numeric bounds and a field description. Bounds alone are not a Score. New rubric definitions support local/hatched execution; hosted storage is deferred. Ordinary scaffolds stay on `2026-09-09.r1`. Explain this before account saving/sharing.
- Use `hatch NAME --config FILE --check --profile jev` for declared profile compatibility. The assessment uses metadata without secrets/inference and does not certify live availability, credentials, token fit, judgment quality or dynamic inputs/steps. Runtime checks actual invocations; the target is not a runtime lock. See `examples/jev-choice-score.json`.

- Cargo AI supports Mistral. The final 0.6.1 checks exclude Mistral from live testing. Offline tests cannot verify the live API. Confirm API access and model availability for the selected workspace.
- `mistral` uses Mistral's hosted Chat Completions API and requires an `api_key` profile or explicit token
- `openai` supports direct API-key profiles and the OpenAI-only account-session flow
- `ollama` supports local no-token operation and optional API-key-compatible endpoints
- `xai` uses xAI's Responses API for Grok models and requires an `api_key` profile or explicit token
- Media actions require compatible models and API access for the selected capability. Mistral image generation and speech remain unverified; its transcription route has been exercised.
- Anthropic supports text, URL-text, image input, structured output, and normalized usage; it does not support direct file input or media run steps
- Gemini supports text, URL-text, image input, structured output, normalized usage, JPEG image generation, WAV speech generation, and WAV/MP3 transcription; it sends `store = false` and does not support generic direct file input
- Mistral supports text, URL-text, strict structured output, normalized usage, PNG image generation through its image tool, WAV/MP3 speech with an existing saved voice ID, and WAV/MP3 transcription; it does not support image or generic file input for text inference
- xAI supports text, URL-text, strict structured output, normalized usage, JPEG image generation/editing, WAV/MP3 speech, and WAV/MP3 transcription; it sends `store = false` for text inference and does not support image or generic file input for that inference route
- for real Anthropic credentials, create the profile first and pipe the key to `cargo ai profile set <name> --stdin`; never put a key in agent JSON or guidance
- for real Gemini credentials, create the profile first and pipe a Google AI Studio key to `cargo ai profile set <name> --stdin`; never put a key in agent JSON or guidance
- for real Mistral or xAI credentials, create the provider API profile first and pipe the key to `cargo ai profile set <name> --stdin`; never put a key in agent JSON or guidance
- a Claude.ai paid plan and Anthropic Console API billing are separate; do not imply that the consumer subscription supplies an API key or credits
- choose a current model available to the user's provider account instead of inventing a model ID or treating examples as a built-in allowlist
- In a build advertising account discovery, `cargo ai models list --profile NAME` or explicit `--server openai --auth openai_account` can supply picker-visible exact IDs from an existing file-backed commercial Codex session. Listing needs no valid current model, performs no login/refresh/inference, and does not prove capability or invocation access. Profiles follow the current shared Codex session; separate Cargo AI homes do not isolate it. Refresh after account switches and retain manual selection when discovery is unavailable.
- Account discovery works independently of the installed Codex executable. Optional JSON `compatibility.client_version` reports Cargo AI's maintained request contract, not the installed CLI version; updating Codex alone does not change it or guarantee a missing model will appear.
- preserve the authored output schema and fail closed if the provider rejects it or returns invalid JSON; never weaken constraints, switch models, or fall back to another provider silently
- a parent may use one provider while a media or child-agent step selects another saved profile explicitly

When the user says they need a reusable local tool or native helper:
- confirm that they really need a project-local `kind: "tool"` capability rather than a plain `exec` step
- if they need new executable code and Cargo is available, prefer Rust inside a `cargo ai add tool <name>` scaffold instead of ad hoc Python, Node, or shell helper scripts
- if yes, switch to `.cargo-ai/guidance/tool-authoring.md`
- use the narrower tool files only as needed:
  - `tool-contract.md` for scaffold and protocol details
  - `tool-child-agents.md` when the tool must call child agents
  - `tool-hardening.md` for dependency and hardening review
- keep the tool workflow separate from the agent JSON workflow, then wire them back together with `cargo ai tools check --config <agent.json>`

When the user wants to share, install, update, or roll back reusable agents/tools as a package:
- use `package-workflow.md`
- inspect one definition with `cargo ai requirements --config FILE`, or the explicit `[build.NAME]` agent selection with `cargo ai requirements --build-profile NAME`, before choosing model and support dependencies; these reports do not certify compatibility
- keep the formal term `Cargo AI package`
- make sure the project has `.cargo-ai/project.toml` `[project]` identity and an explicit `[build.<profile>]`
- use `cargo ai package` for local package artifacts, `cargo ai packages install` for local machine installs, and `cargo ai packages publish|pull|list --account|update|rollback` for hosted package workflows

## Access And Saved Profiles

Separate authoring-host access, runtime-provider access, and optional Cargo AI hosting. The assistant that authors an agent does not automatically supply credentials for its later CLI runs. Local execution does not require a Cargo AI hosted account. Choose a supported provider/model that the user can access, then inspect existing profiles before creating another:

```bash
cargo ai profile list
cargo ai profile show PROFILE_NAME
cargo ai profile set PROFILE_NAME --default
cargo ai run ./my_agent.json --profile PROFILE_NAME
```

An explicit `--profile NAME` must resolve that saved profile; a missing name fails without selecting the default. Omitting `--profile` permits the configured default. Runtime flags such as `--model` override the selected profile in both direct and hatched execution. `hatch --profile` only checks compatibility while building; pass `--profile` again when running the exported executable.

Use regular saved profiles for provider authentication. Create the provider profile with its documented auth mode before storing a key. For native setup, launch `cargo-ai` directly with arguments `profile`, `set`, `PROFILE_NAME`, `--stdin`; write the key from a secure entry field to the child's pipe and close it to signal EOF. Never place the secret in shell commands/history, process arguments, JSON, or logs. Keep `CARGO_AI_HOME` and supported credential-storage configuration consistent between setup and runs; stdin uses the existing store.

Profile stdin accepts at most **16,384 raw bytes**, including trailing newline bytes, and rejects terminal stdin without prompting. It reads through EOF (failing once the limit is exceeded), removes trailing CR/LF and trims surrounding spaces/tabs. Empty content, remaining embedded CR/LF, NUL, and invalid UTF-8 fail before storage. No newline, LF, and CRLF are accepted. `--token`, `--stdin`, `--env`, and `--clear-token` remain mutually exclusive; existing non-stdin interfaces remain available, but direct piped stdin is preferred for native secret entry. Successful completion follows credential and metadata persistence; storage/configuration failure exits nonzero, and a partial write is not a rollback.

If hosted features are wanted, registration and email confirmation are separate from provider authentication. Native clients can launch `cargo-ai` with `account`, `confirm`, `--stdin`, write the code to the pipe, and close it. Confirmation uses the same input rules with a **1,024-byte** raw limit; codes need not be numeric. Supply exactly one source: `--stdin` or the compatible positional code (which exposes it in process arguments). Keep registration, confirmation, and `account status` in the same selected environment. Stdin is not lifecycle consent: obtain the existing registration acknowledgment that confirmation can reactivate an account and cancel pending deletion before removal begins.

Confirmation succeeds only after server acceptance and valid required credentials plus local metadata are saved. Known local persistence failure means the account was confirmed but local setup is incomplete: resolve storage and obtain a fresh code through registration when needed; do not assume the original code remains usable. A transport failure can leave the server outcome unknown; reconcile status where possible or contact the administrator before retrying blindly. After success, use `cargo ai account status` in the same environment.

`runtime_vars` and model inputs are not secret fields or a vault. For a trusted tool's separate service credential, pass a nonsecret path/reference and let the tool resolve it. This does not provide exclusive access or prevent disclosure by the tool; see [secret handling boundaries](agent-definition-contract.md#secrets-and-runtime-values).

## How To Drive The Conversation

- Keep the questions in plain language.
- Ask only for information needed to draft the first JSON.
- Explain the inferred pattern in plain language after you have enough detail.
- Prefer examples over abstract explanations.

## What To Do Next

1. Use `pattern-selection.md` to infer the right Cargo AI shape.
2. If the request truly needs a local tool, use `tool-authoring.md`, keep the Rust tool crate small, and put custom behavior in `src/tool.rs` instead of rewriting the protocol adapter.
3. If the tool needs crates.io dependencies, apply `tool-hardening.md` dependency discipline before editing `Cargo.toml`.
4. Before presenting a tool as complete, perform the `tool-hardening.md` hardening review.
5. Copy the closest example from `examples/`.
6. Decide which inputs are baked into JSON, which are caller-supplied runtime inputs, and whether any action behavior belongs in `runtime_vars`.
7. If the caller needs usage or timing accounting, use `usage-ledger.md` for run commands and integration notes.
8. If the user wants reusable package distribution, switch to `package-workflow.md` after the agent/tool shape is valid.
9. Draft the JSON in canonical field order.
10. If the flow becomes complex, recommend a same-name sidecar Markdown file.
11. Validate with:
   - `cargo ai hatch <agent-name> --config <config.json> --check`
12. Fix reported errors before building. `hatch --check` uses the Cargo dev profile without exporting a binary; ordinary hatch exports a release-profile executable. Keep Cargo compile profiles separate from project build profiles that select package inputs.

## Behavioral Defaults

- Prefer the most minimal portable approach that satisfies the user's goal.
- Use platform-specific steps only when the user explicitly wants local-machine behavior or the task cannot be met portably.
- Remember that runtime input flags replace the full baked `inputs` array unless the caller sets `--input-mode append` or `--input-mode prepend`. If a run still needs text instructions plus a runtime file, URL, or image in replace mode, supply both kinds of runtime inputs.
- Prefer boxed ASCII diagrams for explanations by default.
- If Mermaid rendering is clearly supported, offer it as an option and ask whether the user wants it.

## Local Data Ownership

Inspect `.cargo-ai/project.toml` before choosing output paths. `cargo ai new` sets `[runtime] data_root = ".cargo-ai/data"`; `cargo ai init` leaves adoption explicit for existing work. Do not add or remove it silently. In an opted-in project, writing tools and Cargo AI-controlled outputs use the fixed project data root. Keep definitions, immutable inputs, and source code outside it. Read `tool-authoring.md`, `tool-child-agents.md`, and `package-workflow.md` before adapting older tool paths or shipping a project.

## Optional application integration

For a native wrapper or script integration, check installed `cargo ai capabilities --output-format json` before selecting `--output-format json --output-schema-version 1` or the advertised `run` NDJSON stream. Keep existing definition-input flags, consent and credential handling unchanged. `cargo ai models list --profile NAME --output-format json` can discover supported catalog IDs without inference; listing does not establish invocation access, and saved API-key discovery requires explicit file storage. Use draft bounded stdin or manual entry for unsupported stores/connections.

The public [machine interface](https://github.com/cargo-ai/cargo-ai/blob/develop/docs/machine-interface.md) and [payload reference](https://github.com/cargo-ai/cargo-ai/blob/develop/docs/machine-payloads.md) describe these optional interfaces. Do not assume source documentation means an older installation or generated child has the capability.


Use case-insensitive `--thinking on` / `off` for qualified Boolean controls, or `--thinking-choice VALUE` for an exact name such as literal `on`. Discovery supplies Boolean availability/default separately from named levels. Unsupported selections use provider default with a notice. See [Thinking Selection](agent-definition-contract.md#thinking-selection).
