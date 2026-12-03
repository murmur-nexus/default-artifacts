![](https://murmur-static.s3.eu-north-1.amazonaws.com/assets/logo-default-transparent-white-32.png)

# murmur-artifacts

Default Murmur artifacts shipped with the runtime.

Every artifact here is published under scope `murmur`: the artifact in `tools/tool-read/` is
`murmur/tool-read`, which is how a capsule's `artifacts:` names it and how it installs:

```bash
mur install -g murmur/tool-read@0.6.0
```

```yaml
artifacts:
  - name: murmur/tool-read
    version: "0.6.0"
```

Installing by scoped name needs `mur` 0.7.0 or later. `mur` v0.6.0 and earlier have no
`murmur/<name>` form and do not read the release's `artifacts-index.json`.

The tables below give each artifact's bare name, which is also the tool name the model calls.
Each one's version is the `version:` in its own `murmur.yaml`; `./scripts/list-artifacts.sh`
lists them all. A release publishes every artifact and the `artifacts-index.json` that
`mur install` resolves them from — see [BUILD.md](./BUILD.md).

## Inference drivers

WASM components (`runtime: driver`). Export `murmur:tool/run` (`world driver`) and translate between the Murmur canonical inference format and each provider's native API. These are the drivers a `transport: http` capsule uses; a process driver is also `runtime: driver` but exports a different interface — see [Process drivers](#process-drivers).

| Artifact | Location | Description |
|---|---|---|
| `driver-anthropic` | `drivers/driver-anthropic/` | Anthropic Messages API, with extended thinking and prompt-cache breakpoints; caching is tuned by a `config:` block on its manifest entry. Sizes each image to the model's resolution tier and sends a tool's image inside its `tool_result`. Offers a computer tool (`provider_tool: {kind: computer}`) as Anthropic's own computer tool, scaling Claude's coordinates back to the display |
| `driver-baseten` | `drivers/driver-baseten/` | Baseten Model APIs Chat Completions — `zai-org/GLM-5.3` only, which always reasons; reasoning effort is tuned by `inference.driver.config`, which rejects any key it does not read; the reasoning goes back on later turns unless the capsule sets `replay_reasoning: false`, and a task's turns share Baseten's session affinity |
| `driver-deepseek` | `drivers/driver-deepseek/` | DeepSeek API — `deepseek-flash` and `deepseek-v4-pro`, with thinking mode; any other model is refused |
| `driver-huggingface` | `drivers/driver-huggingface/` | Hugging Face Inference Providers router Chat Completions — open models pinned to one backend each as `<org>/<model>:<provider>` (`openai/gpt-oss-120b:groq`, `Qwen/Qwen3.8-27B:cerebras`); a bare model name, the router's `:fastest`, `:cheapest` and `:preferred` policies and any unlisted id are refused; reasoning effort and reasoning replay are tuned by `inference.driver.config` wherever the backend documents them, which rejects any key it does not read |
| `driver-moonshotai` | `drivers/driver-moonshotai/` | Moonshot AI Chat Completions API — the K3 models `kimi-k3.1-pro`, `kimi-k3.1-pro-highspeed` and `kimi-k3`, and the K2 models `kimi-k2.7-code`, `kimi-k2.7-code-highspeed` and `kimi-k2.6`, which Moonshot retires by the end of December 2026; reasoning effort (K3), the thinking switch (`kimi-k2.6`) and `json_schema` structured output are tuned by `inference.driver.config`, which rejects any key it does not read or the model cannot honour |
| `driver-openai` | `drivers/driver-openai/` | OpenAI API — sends each model it lists to the Responses or Chat Completions endpoint that model's page lists, and refuses any other model; reasoning summaries, effort and verbosity are tuned by `inference.driver.config`, which rejects any key it does not read. Sizes each image to the model's dimension and patch limits, and sends a tool's image in its `function_call_output` (Responses) or in a user message after the tool messages (Chat Completions). Offers a computer tool (`provider_tool: {kind: computer}`) as OpenAI's `computer` tool on Responses models that list it, running each `computer_call` as an ordered group of tool calls |
| `driver-vllm` | `drivers/driver-vllm/` | A self-hosted vLLM server — any model id the server serves, passed through unchanged with no model table; Chat Completions with tool calls and reasoning, or Completions with one plain prompt string, chosen by `surface`; `structured_outputs` (constrained output) and `temperature` are forwarded from `inference.driver.config`, which rejects any other key; keyless or with a key |
| `driver-xai` | `drivers/driver-xai/` | xAI Responses API — `grok-4.7`, `grok-4.6` and `grok-build-0.1` on an xAI API key, and any other model is refused; stateless, with response storage at xAI off, the whole history resent and each turn's encrypted reasoning sent back on later turns; reasoning effort and `json_schema` structured output are tuned by `inference.driver.config`, which rejects any key it does not read or the model cannot honour; refuses image blocks |
| `driver-zai` | `drivers/driver-zai/` | Z.ai Chat Completions API — `glm-5.3` only, which always reasons; reasoning effort is tuned by `inference.driver.config`, which rejects any key it does not read; the reasoning goes back to Z.ai on every later turn unless the capsule sets `replay_reasoning: false` |

All nine report the provider's own token counts on an optional top-level `usage` object of the response — `input_tokens`, `output_tokens`, `cached_tokens`, `cache_write_tokens` — which Murmur carries onto the `inference` trace event. `input_tokens` counts only the request tokens neither read from nor written to the prompt cache, so `input_tokens + cached_tokens + cache_write_tokens` is the provider's total request count, whichever way the provider itself splits it. Each member is independently optional and is omitted, never zero-filled, when the provider did not report it. Murmur also sends a `prompt_cache_key` routing hint: `driver-openai` and `driver-xai` forward it into the provider body, `driver-baseten` sends a SHA-256 of it as Baseten's `x-session-affinity` header, and the other six drop it, because none of those provider APIs, nor the self-hosted servers `driver-vllm` reaches, defines a cache-key field. See each driver's own README for the per-provider field mapping.

All nine also take the endpoint they talk to from the host, in
`MURMUR_INFERENCE_ENDPOINT`, and none of them carries a provider URL of its own.
The capsule manifest therefore names the provider as `gateway.endpoint` on the
driver's `artifacts:` entry, with the key as `gateway.api_key` (or `gateway.keyless: true` for
a server that takes none); the runtime hands
the driver its own loopback gateway plus that endpoint's path, and attaches the
key to each request it sends on. An endpoint that is absent, empty or
whitespace-only is refused before any request is built, never replaced with a
provider default.

All nine stream text and thinking, and report each tool call while the model is still writing
it, through `murmur:stream/events@0.1.0`: the call's start, with the id and name of the
`tool_call` the driver will return, then a rising UTF-8 byte count of its arguments, never the
arguments themselves. On `transport: http` these become `tool-call-started` and
`tool-call-progress` frames ahead of the call's `artifact`. murmur v0.6.0 is the first release to
serve that interface. A `mur` that can install these artifacts by scoped name (0.7.0 or later,
see above) refuses a driver release built before it at launch, with `E-WIT-LEVEL-001`:

| Artifact | First release on `murmur:stream/events` |
|---|---|
| `driver-anthropic` | 0.10.0 |
| `driver-baseten` | 0.1.0 |
| `driver-deepseek` | 0.8.0 |
| `driver-huggingface` | 0.1.0 |
| `driver-moonshotai` | 0.7.0 |
| `driver-openai` | 0.9.0 |
| `driver-vllm` | 0.1.0 |
| `driver-xai` | 0.1.0 |
| `driver-zai` | 0.1.0 |

See each driver's "Tool-call progress" section for the provider event each report is taken from.

All nine hold at most 1024 tool calls per streamed turn, numbered 0 through 1023 by the provider's
own `index` (`driver-anthropic` counts content blocks; `driver-openai` applies it on Chat
Completions only; `driver-xai` counts Responses output items by `output_index`). A stream naming index 1024 or more fails the turn with a `driver:` error that
names the index and the limit, before anything is stored for it. Each driver's README gives the
exact message.

Eight of the nine declare the output cap and context window of the models they serve, under `models:` in
their `murmur.yaml`, and `max_input_tokens` for a model whose provider documents an input ceiling
below the window. Of the eight providers, only OpenAI documents one. A murmur release after v0.7.0
takes a capsule's `inference.max_tokens` and `context.max_tokens` from that table when the capsule
leaves them unset, and compacts against the input budget,
`min(max_input_tokens, context_window − output cap)`. A model a driver does not list still needs
`inference.max_tokens`, or the launch is refused with `E-RUN-052`, and needs `context.max_tokens`
for compaction to run; `driver-baseten`, `driver-deepseek`, `driver-huggingface`, `driver-moonshotai`,
`driver-openai`, `driver-xai` and `driver-zai` then refuse it on the first inference call. `driver-vllm` declares no `models:`: it passes any model id through to the server
unchanged, so its capsules set `inference.max_tokens` and `context.max_tokens` themselves (its
README, "Model scope"). Each other driver's README lists its models, the numbers and their sources,
and the models it accepts without declaring or refuses:

| Artifact | First release with `models:` | README section |
|---|---|---|
| `driver-anthropic` | 0.14.0 | "Model limits", "Models without declared limits" |
| `driver-baseten` | 0.1.0 | "Model scope" |
| `driver-deepseek` | 0.13.0 | "Model limits", "Models this driver refuses" |
| `driver-huggingface` | 0.1.0 | "Model scope" |
| `driver-moonshotai` | 0.12.0 | "Model limits", "Models this driver refuses" |
| `driver-openai` | 0.14.0 | "Endpoints", "Model limits", "Models this driver refuses" |
| `driver-xai` | 0.1.0 | "Model limits", "Models this driver refuses" |
| `driver-zai` | 0.1.0 | "Model scope" |

## Hooks

WASM components (`runtime: hook`) that attach to lifecycle events. Each hook declares its `binding`, `execution_mode`, and `commit_policy` in its own `murmur.yaml`; where a field is omitted the runtime defaults apply (all events, async, no commit).

| Artifact | Location | Binding | Mode | Commit policy | Description |
|---|---|---|---|---|---|
| `hook-debug` | `hooks/hook-debug/` | *(all events)* | async | none | Writes a JSONL event log to `hook-debug.jsonl` in the session records directory's `hooks/` |
| `hook-command-guard` | `hooks/hook-command-guard/` | `on-shell` | blocking | deny | Refuses a shell command before it runs when it matches an operator-written rule — a denied program, a program with argument conditions such as `rm -rf` or `git push --force`, or a pattern — and decides commands it cannot read by `on_unclear` |
| `hook-compact` | `hooks/hook-compact/` | `on-compaction` | blocking | replace-context | Compacts conversation history when the session token threshold is reached |
| `hook-diff-summary` | `hooks/hook-diff-summary/` | *(all events)* | blocking | none | Snapshots files before each `tool-write` and `tool-edit` call and emits a structured unified-diff summary at end of turn; requires `tool-write` and `tool-edit` 0.1.0 or later |
| `hook-memory` | `hooks/hook-memory/` | `on-task-start` | blocking | seed-context | Seeds a task with the relevant part of the conversation that came before it, read from the runtime's durable conversation record |
| `hook-shell-desc` | `hooks/hook-shell-desc/` | `on-stage` | blocking | write-manifests | Returns tool manifests for common non-interpreter shell binaries at staging time, stating what each takes and returns; shell interpreters keep the runtime's own description |
| `hook-eval` | `hooks/hook-eval/` | *(all events)* | async | none | Scores sessions against configured scorers and writes `eval.jsonl` in the session records directory's `hooks/`, where `mur eval` reads it |
| `hook-grafana` | `hooks/hook-grafana/` | *(all events)* | async | none | Exports OTel spans to a Grafana Tempo OTLP/HTTP endpoint |
| `hook-regression-verifier` | `hooks/hook-regression-verifier/` | *(all events)* | blocking | reopen-task | Reopens a task whose edits broke previously-passing tests; appends each verdict to `regression-verifier.jsonl` |

Hooks have no filesystem by default. A hook that writes a record — `hook-debug`, `hook-eval`, `hook-regression-verifier` — is granted `capabilities.filesystem.records: true` on its own `artifacts:` entry, and writes into the `hooks/` directory of the session's records directory (`$MURMUR_RECORDS_DIR/hooks/`, or `~/.murmur/records/<workdir root>/<session-id>/hooks/` on disk), beside the session's `trace.jsonl`. `hook-diff-summary` reads files in the work folder, so it is granted `capabilities.filesystem.scope` instead. The records directory and `records: true` need `mur` 0.7.0 or later; v0.6.0 and earlier ignore `records` with a `W-SEC-019` warning and preopen nothing for the hook.

## Process drivers

WASM components (`runtime: driver`) for `transport: process`, where the capsule drives a
harness CLI — a coding agent with its own loop — instead of calling a model. They export
`murmur:driver/process` (`world process-driver`) and import nothing of Murmur's: the runtime
grants a process driver nothing at all. A process driver holds no credential and declares no
`upstream_auth:` block, because the harness authenticates itself. That is the point of the
transport: a turn spends a subscription rather than an API key.

The exported interface, not the artifact name, is what tells a process driver from an inference
driver.

| Artifact | Location | Description |
|---|---|---|
| `driver-claude-code` | `drivers/driver-claude-code/` | Drives the `claude` CLI (Claude Code): the argv for a turn, the task as one JSON line on stdin, the MCP config pointing the harness at the capsule's tool bridge, and the interrupt control request. Reads the harness's stdout back into events — streamed text and thinking, tool calls and results, retries, and a turn that ended or failed, with a failure read from `is_error` and `api_error_status` rather than `subtype`. Reports the input, output, cache-read, cache-creation and thinking token counts Claude Code prints for a turn, as totals for the run the interface asks for. Reports a tool call as soon as the model starts writing it, then the running byte count of its input, never the input itself. Turns each subscription rate limit line into one `quota` event: the `five-hour` and `seven-day` windows, any other window `claude` names, and `overage`. With `prompt_suggestions: true` under `inference.driver.config`, passes on `claude`'s suggested next prompt as `suggested-prompt`. Exports `murmur:driver/process@0.4.0`, so it needs murmur v0.9.0 or later. Turns off Claude Code's session scheduler, and when the capsule grants `tool-nexus-trigger`, or else `nexus`, tells the model in one line to ask Nexus to wait with that tool |
| `driver-codex-cli` | `drivers/driver-codex-cli/` | Drives OpenAI's `codex` CLI (Codex) with `codex exec --json`, so a turn spends the ChatGPT subscription `codex` is logged into: the argv for a turn, the system prompt as a private instructions file, `-c mcp_servers.<server>.*` overrides pointing the harness at the capsule's tool bridge, the bridge token as one environment variable, and the task on stdin. Codex's own shell, patch, web, browser, image, agent and plugin tools are switched off or refused by a read-only sandbox, and the operator's Codex config is kept out. Reads Codex's JSONL back into events — the session Codex minted, complete text and reasoning, bridged tool calls by bare name with their results, retries, and a turn that ended or failed, with the failure's kind read from its text. Reports token counts for a turn that starts a session; a resumed turn's counts are the thread's running total, so none are reported for it. With `reasoning_effort` and `reasoning_summary` under `inference.driver.config`, sets Codex's reasoning effort and summary. Under mur 0.11.0 the capsule also needs a non-empty `capabilities.shell.allow` (`[true]` is enough), which is what hands the harness the host's TLS trust store. Exports `murmur:driver/process@0.6.0`, so it needs murmur v0.11.0 or later; see its [README](./drivers/driver-codex-cli/README.md) |
| `driver-grok-build` | `drivers/driver-grok-build/` | Drives xAI's `grok` CLI (Grok Build) so a turn spends the SuperGrok subscription `grok` is logged into: the argv for one headless turn, the task file, an agent file pointing the harness at the capsule's tool bridge, and environment switches that keep the operator's Claude Code, Cursor and Codex configuration and Grok's memory out. Refuses a bridge whose names `grok` would not admit, and a `reasoning_effort` that is not one of Grok's canonical levels. Reads the harness's `streaming-messages-json` stdout back into events — streamed text and thinking, bridged `use_tool` calls under their bare tool names with their results unwrapped, a call to anything else as a note, and a turn that ended or failed, with a failure's kind read from its stop reason and error text. Reports the input, output, cache-read and cache-creation token counts `grok` prints for the run. Reports a bridged call once its streamed input names a capsule tool, then the running byte count of its input, never the input itself. Interrupts with SIGINT. Exports `murmur:driver/process@0.6.0`, so it needs murmur v0.11.0 or later |

## Tools

Tool artifacts (`runtime: tool`) exposed to the agent as callable functions. Every tool is a WASM
component (`wasm32-wasip2`, exporting `murmur:tool/run`), shipped as one zip for every platform (see
[BUILD.md](./BUILD.md)).

| Artifact | Location | Description |
|---|---|---|
| `tool-corpus` | `tools/tool-corpus/` | Append-only record store (`append`, `get`, `read_recent`, `search`, `verify`); requires a `capabilities.state` grant and a `config:` block on its manifest entry declaring the record types |
| `tool-create` | `tools/tool-create/` | Scaffolds a new artifact directory (`murmur.yaml`, stub payload, README) for a `wasm` tool or a `hook` |
| `tool-read` | `tools/tool-read/` | Reads a file: `path`, relative to the work folder or absolute inside a host folder the session opened (`mur run --unconfined`, or a `host_paths` entry), optional `start_line`/`end_line`. Returns at most 2000 lines and 100 KB and cuts lines over 2000 characters, with a `truncated` note naming the `start_line` that continues the read. Shows a PNG, JPEG, GIF or WebP file to the model as an image, with its type, size and dimensions. Declares `murmur-destinations: []`, so a `capabilities.filesystem.read_only` grant leaves it free to read; see its [README](./tools/tool-read/README.md) |
| `tool-write` | `tools/tool-write/` | Creates or replaces a file and any missing directories: `path`, `content`. `path` is relative to the work folder or absolute inside a host folder the session opened, and a `read` host folder refuses the write. `path` is declared `format: murmur-destination`, so a `read_only` grant refuses a write under it; see its [README](./tools/tool-write/README.md) |
| `tool-edit` | `tools/tool-edit/` | Replaces text in a file: `path`, `edits`, a list of `{old, new}`. The pairs apply in order, each `old` matching exactly once, all or nothing: one failing pair leaves the file unchanged and the error names it `edit N of M`. `path` is relative to the work folder or absolute inside a host folder the session opened, and a `read` host folder refuses the edit. `path` is declared `format: murmur-destination`; see its [README](./tools/tool-edit/README.md) |
| `tool-find` | `tools/tool-find/` | Searches file contents for a regex: `pattern`, optional `dir`, `glob`, `recursive`, `context_lines`. `dir` is relative to the work folder or absolute inside a host folder the session opened. Stops at 200 matches, 5000 files walked, 32 MiB read or a 500 KB result, returning what it found with a `capped` note. Declares `murmur-destinations: []`; see its [README](./tools/tool-find/README.md) |
| `tool-github` | `tools/tool-github/` | Pushes a local commit range to the operator-pinned GitHub repos so the remote branch lands on the identical SHA, fetches a branch back, and opens, edits, inspects, lists and merges pull requests on those repos (a PR body can come byte for byte from a file); the GitHub token is bound on the entry as `gateway.api_key` and attached by the runtime, never held by the tool, except that an owner the operator maps under `owners` uses its own environment-variable token, and a refused call carries a `request` record |
| `tool-report` | `tools/tool-report/` | The capsule states its own conclusion (`report`, `progress`) into `state/reports/<session_id>.json`, one file per session named by `MURMUR_SESSION_ID`, keeping at most 64 and never the caller's own or one written in the last 7 days; requires a `capabilities.state` grant, and takes an optional `config:` block closing the deliverable-kind and note-stage vocabularies |
| `tool-registry-search` | `tools/tool-registry-search/` | Searches a Murmur artifact index for artifacts, listing every published version of each `scope/name`. Fetches the index over `wasi:http`, so the capsule's `capabilities.network.allow` must list `https://github.com` and `https://release-assets.githubusercontent.com` for the default index; see its [README](./tools/tool-registry-search/README.md) |
| `tool-request-input` | `tools/tool-request-input/` | HITL pause gate — suspends the agent loop and waits for human input via `SendMessage` |
| `tool-tavily` | `tools/tool-tavily/` | Web search through Tavily, returning a bounded plain-text result; the Tavily key is bound on the entry as `gateway.api_key` and attached by the runtime, never held by the tool, and every cost- and size-bearing lever is in the entry's `config:` block |
| `tool-huggingface` | `tools/tool-huggingface/` | Read-only Hugging Face access: search models, datasets, Spaces and papers, inspect a repo (license, tags, files with sizes, card), peek at a dataset's splits, schema and rows, download a file or byte range into the work folder with its sha256, and look up a paper. The Hub is reached through the entry's `gateway:` (the token bound as `gateway.api_key`, or `keyless: true`), the datasets server and CDN directly and keylessly; see its [README](./tools/tool-huggingface/README.md) |
| `tool-transit-board-relay` | `tools/tool-transit-board-relay/` | Acts on a Transit board through the board tool `nexus transit serve` answers: lists, shows and adds cards and whatever else the grant allows, one verb per call, `help` first. A thin relay that knows the envelope and never the verbs, so a new verb needs no relay release. The grant is the entry's `config:` block (`board`, `verbs`, `protect`), checked by nexus on every call; serve's key is bound on the entry as `gateway.api_key: ${NEXUS_TRANSIT_TOOL_KEY}` and attached by the runtime, never held by the tool; see its [README](./tools/tool-transit-board-relay/README.md) |
| `tool-nexus-trigger` | `tools/tool-nexus-trigger/` | Asks Nexus to wait: adds, lists, shows and cancels the triggers of the work folder through the trigger inbox a Nexus window open on it answers (murmur-nexus inbox protocol v1). Every trigger it adds waits for a person's approval in that window. The capsule needs no shell grant; the entry is granted `capabilities.filesystem.scope: .nexus/triggers/inbox` and nothing else, and the tool holds no trigger policy, checking only the label's length and the request's size; see its [README](./tools/tool-nexus-trigger/README.md) |
| `tool-test-report` | `tools/tool-test-report/` | Parses raw test-runner output (cargo, pytest, go, jest) into a structured failure list; `input_path` and `repo_path` are relative to the work folder or absolute inside a host folder the session opened; see its [README](./tools/tool-test-report/README.md) |
| `tool-code-graph` | `tools/tool-code-graph/` | Indexes a Rust and/or Python repo into a SQLite symbol/edge graph at `<repo_path>/.murmur/code-graph.db`; structured queries over stable symbol identities. `repo_path` is relative to the work folder or absolute inside a host folder the session opened, read-write to index; see its [README](./tools/tool-code-graph/README.md) |
| `tool-git` | `tools/tool-git/` | Git operations (clone, checkout, status, diff, commit, push, worktree, and more), each git command run through `murmur:process@0.2.0`, so it needs a `mur` at WIT level 7 or higher (the murmur release after v0.11.0, not tagged yet) and `git` in `capabilities.shell.allow`; on-shell hooks and the `read_only` check judge every git command it runs; see its [README](./tools/tool-git/README.md) |
| `tool-code-coverage` | `tools/tool-code-coverage/` | Spectrum-based fault localization (Ochiai / Tarantula) over per-test LCOV reports, writing suspicion scores onto `tool-code-graph`'s database; `repo_path` and `coverage_dir` are relative to the work folder or absolute inside a host folder the session opened (read-write for `repo_path`); see its [README](./tools/tool-code-coverage/README.md) |
| `tool-browser` | `tools/tool-browser/` | Drives a headless Chrome or Chromium on the capsule's host one action per call: opens a page, reads it as an accessibility tree with refs, clicks, types, presses, selects, waits and goes back with a summary of what changed, reads console errors and failed requests, and saves screenshots. Starts the browser as a session process through `murmur:process@0.2.0` and keeps it until `close` or the session's end, so it needs a `mur` at WIT level 7 or higher (the murmur release after v0.11.0, not tagged yet). Needs one of `chromium`, `chromium-browser`, `google-chrome` or `chrome` in `capabilities.shell.allow`, and on murmur's `scoped` and `sealed` tiers `chrome-headless-shell` under that name. Pins Chrome for Testing's `chrome-headless-shell` as the download of `chromium`, which `mur install` fetches once per host, so a host with no browser needs no hand install. Declares what Chrome needs from the host under `programs:` (its folder, NSS's modules, the fonts, the libraries it links), so a capsule grants only the name and names no host path; see its [README](./tools/tool-browser/README.md) |
| `tool-computer` | `tools/tool-computer/` | The capsule's own 1440x900 virtual display (Xvfb): screenshot, click, drag, scroll, type, keys, wait and zoom, one action per call, each returning the cursor and a PNG screenshot. Starts Xvfb, a window manager and the configured programs as `murmur:process@0.2.0` session processes, so it needs a `mur` reporting WIT level 7 or higher (the murmur release after v0.11.0, not tagged yet) and a Linux host with Xvfb. Declares `provider_tool: {kind: computer}`, so it runs only in a `sealed` capsule; see its [README](./tools/tool-computer/README.md) |
| `tool-repl-js` | `tools/tool-repl-js/` | Code mode: one tool that runs JavaScript in a QuickJS context lasting for the session. A program lists the capsule's tools (`tools()`), calls one (`call`) or several at once (`callAll`) through `murmur:bus`, runs an allowlisted program (`run`, through `murmur:process@0.2.0`) and prints; only what it prints and the value of its last expression reach the model. Named in `code_mode.repl`; needs a `mur` at WIT level 8 or higher (the murmur release after v0.11.0, not tagged yet) and `inference.transport: http`; see its [README](./tools/tool-repl-js/README.md) |

## Skills

Documentation artifacts, each a standard [Agent Skills](https://agentskills.io/specification)
folder holding one `SKILL.md`. No binary or WASM component. Install them into Claude Code, Cursor or
any other agent that reads the standard with:

```bash
npx skills add murmur-nexus/murmur-artifacts
```

or into a Murmur capsule as `murmur/<name>` artifacts with `runtime: skill`, which the runtime
installs as `tools/<name>/SKILL.md` in the session's runtime directory, read-only to the capsule.
Building or installing them through `mur` needs a `mur` containing murmur `35653488` (v0.11.0 or
later). [skills/README.md](./skills/README.md) holds each skill's release history.

| Artifact | Location | Description |
|---|---|---|
| `skill-create-manifest` | `skills/skill-create-manifest/` | Write, review or fix a `murmur.yaml` for a Murmur capsule or for a tool, driver or hook artifact: the complete schema, worked examples, least-privilege guidance and the catalog of the artifacts Murmur publishes |
| `skill-investigation-checkpoint` | `skills/skill-investigation-checkpoint/` | Record and reuse the verdicts of a debugging or root-cause investigation in `checkpoints/decisions.json`, so leads already settled are not re-checked after a compaction or handoff |
| `skill-publish-artifact` | `skills/skill-publish-artifact/` | Make a GitHub repository ready for MAP (`map.murmur.nexus`) to list its `.mur.zip` artifacts: work out the situation, check MAP's minimum requirements and the ideal layout, and write a readiness report before changing anything, handing the person every command that changes GitHub |
| `skill-transit-operator` | `skills/skill-transit-operator/` | Operate a Transit board through nexus's board tool or `nexus transit`: what each verb does to a card and what it can destroy, protected stages and verbs that wait for a person, reading a stall, when to ask a person instead of acting, and ending every reply with what needs the person and the command for each |
| `skill-nexus-trigger` | `skills/skill-nexus-trigger/` | Hand a wait to Nexus instead of waiting yourself: when to create a trigger, never to sleep, poll or loop, how to write its check command, the `tool-nexus-trigger` `add`, `list`, `show` and `cancel` calls, or the `nexus trigger` commands in a shell, when to add `wake` (preferring a check that wakes the agent once over a clock that wakes it on every fire), that a trigger the agent creates waits for the person's approval before its first check, and how to read a `[trigger: <label>]` message |

## WIT

The `wit/` directory is vendored from `murmur/crates/capsule-runtime/wit/` and synced manually whenever the interfaces change. The mirror is deliberately partial: it carries only the artifact-facing subtrees (`guest/`, `hook/`, `process-driver/`) and omits murmur's host-side world, the dead `runtime/` tree, and murmur's docs-reference top-level copies, none of which any artifact in this repo consumes. The relevant worlds:

- `wit/hook/` — `world hook` — implemented by all hook artifacts
- `wit/guest/` — `world driver { ... export murmur:tool/run; }` — implemented by inference drivers
- `wit/guest/` — `world tool { ... export murmur:tool/run; }` — implemented by tool artifacts
- `wit/process-driver/` — `world process-driver { export process; }` — implemented by process drivers

`world hook` in full, from [wit/hook/worlds.wit](./wit/hook/worlds.wit):

```wit
world hook {
  import inference;
  import tokens;
  import murmur:task-io/read@0.1.0;
  import murmur:conversation/read@0.2.0;
  export murmur:hook/lifecycle@0.9.0;
}
```

Every hook is generated against the whole world, so each import is available to
any hook without a manifest change on the artifact side. What each one provides:

| Import | Provides | Granted by |
|---|---|---|
| `inference` | One LLM completion through the capsule's already-configured inference driver | Always available |
| `tokens` | Token counting against the capsule's model | Always available |
| `murmur:task-io/read@0.1.0` | The task's input and the result text its agent loop produced | `capabilities.task_io.read: true` on the hook's entry in the capsule's `murmur.yaml` |
| `murmur:conversation/read@0.2.0` | Paged, newest-first reads of the runtime's durable conversation record, without a `filesystem` grant | `capabilities.conversation.read: true` on the hook's entry in the capsule's `murmur.yaml` |

`murmur:conversation/read` and `murmur:task-io/read` are both default-deny: an
ungranted hook still links and still runs, and its functions return
`not-granted`. There is no staging-time check for either grant, so a hook that
needs one has to detect the refusal itself and say so.
[`hook-memory`](./hooks/hook-memory/) calls all three of
`murmur:conversation/read`, `murmur:runtime/tokens` and `murmur:task-io/read`.

### WIT level 8

`wit/guest/` is mirrored from murmur `d95c68b4` (#423) on `main`. It now holds `murmur:bus@0.1.0`
and `world code-mode`, which imports the bus beside everything `world tool` imports, and
`world tool` imports `murmur:process@0.2.0` (murmur `d2935525`, #419), whose `read` reports when
each stream has ended. A `mur` serves `murmur:process@0.2.0` from WIT level 7 on and
`murmur:bus@0.1.0` from WIT level 8 on. The first murmur release to serve either is the release
after v0.11.0, which is not tagged yet; v0.11.0 serves level 6.

`tool-git`, `tool-browser` and `tool-computer` import `murmur:process@0.2.0`, so their releases
below need a `mur` at level 7 or later, and `tool-repl-js` imports `murmur:bus@0.1.0`, so it needs
level 8. Every other rebuilt artifact imports what it imported before and still fits level 3.
Hooks and process drivers did not move.

| Artifact | First release on this mirror |
|---|---|
| `driver-anthropic` | 0.22.0 |
| `driver-baseten` | 0.8.0 |
| `driver-deepseek` | 0.20.0 |
| `driver-huggingface` | 0.2.0 |
| `driver-moonshotai` | 0.19.0 |
| `driver-openai` | 0.22.0 |
| `driver-vllm` | 0.1.0 |
| `driver-xai` | 0.2.0 |
| `driver-zai` | 0.10.0 |
| `tool-browser` | 0.6.0 |
| `tool-code-coverage` | 0.8.0 |
| `tool-code-graph` | 0.9.0 |
| `tool-computer` | 0.4.0 |
| `tool-corpus` | 0.11.0 |
| `tool-create` | 0.13.0 |
| `tool-edit` | 0.6.0 |
| `tool-find` | 0.6.0 |
| `tool-git` | 0.9.0 |
| `tool-github` | 0.8.0 |
| `tool-huggingface` | 0.1.0 |
| `tool-nexus-trigger` | 0.1.0 |
| `tool-read` | 0.6.0 |
| `tool-registry-search` | 0.8.0 |
| `tool-repl-js` | 0.1.0 |
| `tool-report` | 0.10.0 |
| `tool-request-input` | 0.10.0 |
| `tool-tavily` | 0.11.0 |
| `tool-test-report` | 0.8.0 |
| `tool-transit-board-relay` | 0.3.0 |
| `tool-write` | 0.6.0 |

### WIT level 4

`wit/guest/` also holds `murmur:process@0.1.0`, from murmur `6750b5f9` on `main` (murmur
`f9d4a1f8`, #390, added it), and `world tool` imports it. It lets a tool start programs that live
for the whole session and connect to their loopback ports, or run one to completion and read its
output. A `mur` serves it from WIT level 4 on, and murmur v0.10.0 is the first release that does;
v0.9.0 serves level 3.

A component's level follows the interfaces it actually imports and exports, not the world it was
built from. `tool-browser` 0.5.0, `tool-git` 0.7.0 and `tool-computer` 0.2.0 are the only artifacts
here that import `murmur:process`, so they are the only ones that need level 4; an older `mur`
refuses them with `E-WIT-LEVEL-001`. Every other WASM tool and driver still fits level 3.

### WIT level 3

`wit/guest/` is at WIT level 3: `murmur:tool@0.2.0`, whose `tool-result` carries an `attachments`
list a tool names its image files in. Every WASM tool and every `transport: http` driver here
exports `murmur:tool/run@0.2.0` from the release below on, and loads only on a `mur` that serves
WIT level 3 (`mur version` prints the level). murmur `a9ea4726` is the first commit that does; no
murmur release has it yet (v0.8.0, the newest tag, serves level 2). An older `mur` refuses these
releases at install or launch with `E-WIT-LEVEL-001`, so keep the previous release of each until your `mur`
serves level 3. Hooks and process drivers did not move.

| Artifact | First release on WIT level 3 |
|---|---|
| `driver-anthropic` | 0.18.0 |
| `driver-baseten` | 0.5.0 |
| `driver-deepseek` | 0.17.0 |
| `driver-huggingface` | 0.1.0 |
| `driver-moonshotai` | 0.16.0 |
| `driver-openai` | 0.18.0 |
| `driver-vllm` | 0.1.0 |
| `driver-xai` | 0.1.0 |
| `driver-zai` | 0.7.0 |
| `tool-code-graph` | 0.7.0 |
| `tool-corpus` | 0.8.0 |
| `tool-create` | 0.10.0 |
| `tool-edit` | 0.2.0 |
| `tool-find` | 0.2.0 |
| `tool-github` | 0.4.0 |
| `tool-read` | 0.2.0 |
| `tool-report` | 0.7.0 |
| `tool-request-input` | 0.7.0 |
| `tool-tavily` | 0.8.0 |
| `tool-transit-board-relay` | 0.1.0 |
| `tool-nexus-trigger` | 0.1.0 |
| `tool-test-report` | 0.6.0 |
| `tool-code-coverage` | 0.6.0 |
| `tool-write` | 0.2.0 |

The `wit-sync` CI job verifies the mirror stays byte-identical to the murmur commit pinned by
`MURMUR_REV` in [.github/workflows/build.yml](./.github/workflows/build.yml); the mirror and the
pin always move together, with `./scripts/murmur-pin.sh --set <commit>`.

See [BUILD.md](./BUILD.md) for exact build and re-pin commands.

## License

Apache-2.0 — see [LICENSE](./LICENSE).
