# Workflow authoring

Cowboy workflows are Lua files that compile into a durable workflow graph. A run starts at the workflow head step, each step returns one `action.*` value, and the action output status routes to the next step.

```text
.lua source
  -> role(...) declarations
  -> step(...) declarations with run(ctx)
  -> workflow(name, head)
  -> status transitions: step:on(status, next_step)
```

The Lua VM is sandboxed and recreated for each compile or step execution. Persist run state through action outputs and `ctx.prev`; do not depend on mutable Lua globals surviving between steps.

## File placement

Custom workflows are `.lua` files under a configured `workflow_dirs` entry. By default, Cowboy scans `${XDG_CONFIG_HOME:-~/.config}/cowboy/workflows`, so a user workflow can live at `~/.config/cowboy/workflows/my-workflow.lua`. For project-local workflows, add a project directory such as `.cowboy/workflows` to `workflow_dirs` in `${XDG_CONFIG_HOME:-~/.config}/cowboy/config.toml`, then put `.lua` files under that directory:

```toml
workflow_dirs = [".cowboy/workflows", "~/.config/cowboy/workflows"]
```

Cowboy scans configured workflow directories recursively and uses each relative `.lua` path as the workflow id without the `.lua` suffix; for example, `.cowboy/workflows/review/security.lua` is cataloged as `review/security`. The built-in default workflow is always available, so custom workflows only need to be added when the default developer flow is not enough.

`workflow_dirs` is a low-to-high precedence overlay stack. When multiple roots
contain the same relative Lua path, the later root provides that workflow entry.
Its `require` calls search the selected root first, then each lower-precedence
root. This permits a project overlay such as `github/assignment.lua` to reuse
`github/common.lua` from a base directory while still overriding that helper
locally. Imports must remain relative paths inside one of those roots; absolute
paths, `..` traversal, and escaping symlinks are rejected rather than falling
back. Cowboy snapshots the resolved entry and every imported file, so resumed
runs are unaffected by later source changes.

A workflow file must return one `workflow(...)` table:

```lua
local implement = step("implement")
implement.run = function(ctx)
  return action.status { status = "success" }
end

return workflow("my-workflow", implement, {
  description = "Short selector-facing description"
})
```

## Core authoring API

### `cowboy.log.<level>(message)`

Use `cowboy.log.error`, `warn`, `info`, `debug`, or `trace` to write a UTF-8
string to Cowboy's diagnostic log without changing the step's action:

```lua
step.run = function(ctx)
  cowboy.log.info("Starting step " .. ctx.current_step)
  return action.status { status = "success" }
end
```

Messages are limited to 64 KiB and use the `cowboy_workflow_lua::workflow`
logging target. Non-string, invalid UTF-8, and oversized messages cause a Lua
error, even when the log level is filtered out. Messages follow the usual
`COWBOY_LOG` / `RUST_LOG` filtering; the product's default level is `info`.
These are diagnostic logs, not persisted workflow events or TUI transcript
messages. Run and step identifiers are not added automatically. Do not log
secrets or sensitive request data. The Lua VM is recreated when a workflow is
compiled or a step is evaluated, including for some inspection operations, so
top-level and step log calls can run more than once and do not guarantee that an
action was dispatched.

### `role(id, config)`

Declares reusable role metadata.

```lua
local developer = role("developer", {
  instructions = "Implement focused changes and explain the result.",
  agent = "default",
  language = "rust"
})
```

Accepted forms:

```lua
role("developer")
role("developer", "Instruction text")
role("developer", { instructions = "Instruction text", agent = "planner", custom = "metadata" })
```

Rules:

- `id` must be a non-empty string.
- `instructions` defaults to `""`.
- `agent`, when present, must be a non-empty string naming a configured `[[agents]]` entry.
- Extra table fields other than `instructions` and `agent` are preserved as role properties in the compiled definition.
- `action.agent` and `step(..., { role = ... })` accept either the role table or the role id string.
- The role id is also the agent-session reuse key within a run. Keep ids stable and role-specific.

### `step(id, config)`

Declares one workflow state. Every step must define `step.run = function(ctx) ... end`.

```lua
local implement = step("implement", {
  role = developer,
  purpose = "make code changes"
})

implement.run = function(ctx)
  return action.agent {
    role = developer,
    prompt = "Implement the approved change using the selected workflow context.",
    output = {
      status = { "success", "failed", "needs_fix" },
      fields = {
        summary = "string",
        files = "array"
      }
    }
  }
end
```

Accepted config fields:

- `role`: optional default role metadata for the step; preserved on `ctx.step.role` and validated against declared roles.
- `run`: optional function supplied inline instead of assigning `step.run` later.
- Any other fields become `ctx.step.properties` at runtime.

Runtime context passed to `run(ctx)`:

| Field | Meaning |
| --- | --- |
| `ctx.request` | Original user request for the run. |
| `ctx.user_inputs` | Ordered initial request plus every durably accepted on-the-fly prompt; see schema below. |
| `ctx.run_id` | Stable run id. |
| `ctx.fields` | Trusted caller-supplied fields (`cowboy run --field key=value`), or an empty table. |
| `ctx.workflow.name` | Current workflow name. |
| `ctx.workflow.head` | Workflow head step id. |
| `ctx.current_step` | Current step id. |
| `ctx.now_unix_ms` | UTC Unix time in milliseconds, sampled once before evaluating the current step. |
| `ctx.step.id` | Current step id. |
| `ctx.step.role` | Current step's configured role id, or `nil`. |
| `ctx.step.properties` | Non-reserved fields from the step config. |
| `ctx.prev` | Latest completed step output, including completed wait-for-input inputs, or `nil` on the first step. |
| `ctx.prev.started_at_unix_ms` | Recorded start time of the previous step, in UTC Unix milliseconds. |
| `ctx.prev.completed_at_unix_ms` | Recorded completion time of the previous step, in UTC Unix milliseconds, when available. |
| `ctx.steps_executed` | Number of already-executed steps in the run. |
| `ctx.system.os` | Host operating system (`std::env::consts::OS`), e.g. `linux`. |
| `ctx.system.arch` | Host CPU architecture (`std::env::consts::ARCH`), e.g. `x86_64`. |
| `ctx.system.family` | Host OS family (`std::env::consts::FAMILY`), e.g. `unix`. |
| `ctx.system.hostname` | Machine hostname, or `nil` if unavailable. |
| `ctx.system.username` | Current user name, or `nil` if unavailable. |
| `ctx.system.home_dir` | Home directory (`HOME`/`USERPROFILE`), or `nil` if unavailable. |
| `ctx.system.cwd` | Process working directory, or `nil` if unavailable. |

`ctx.user_inputs` has this exact shape and is ordered by `sequence`:

```lua
{
  {
    sequence = 0,
    kind = "initial",
    content = "the original request",
    submitted_at = "2026-01-02T03:04:05.000Z",
  },
  {
    sequence = 1,
    kind = "follow_up",
    content = "the first accepted on-the-fly prompt",
    submitted_at = "2026-01-02T03:05:06.000Z",
  },
}
```

Sequence `0` is synthesized from `WorkflowRun.original_request` and the run's
creation timestamp. Durable follow-ups start at `1`. Timestamps are UTC RFC
3339 with millisecond precision and a `Z` suffix. Cowboy uses
`content.trim().is_empty()` only to reject empty input, then stores and forwards
every accepted string byte-for-byte, including leading/trailing whitespace and newlines.
`ctx.request` remains the unchanged original request.

Ordinary runs use `"kind": "initial"` for sequence `0`. A terminal TUI restart
creates a new run whose sequence `0` uses `"kind": "restart"` and whose
`content` is the exact restart submission, including leading/trailing whitespace
and newlines. Restart does not expose inputs from the source run.

Every fresh agent session receives the complete `ctx.user_inputs` history.
Reused sessions receive only entries whose sequence has not already been
delivered, regardless of the workflow-authored `prompt`.
Inputs to `action.wait_for_input` are deliberately excluded: they remain available
only through `ctx.prev.fields.input` because they are workflow control-point
answers rather than on-the-fly direction.

### Agent prompt layering

The Rust agent layer is the canonical final prompt assembler. Legacy
prompt-only actions retain their existing full-prompt behavior. Structured
actions separate a stable task contract from the current turn. The role block
is sent once per backend session; task instructions and deliverable format are
sent once per `(run, role, task.key, contract fingerprint)`; recovery context is
sent with that contract and after fresh-session fallback; the current turn and
new user-input sequences are sent per dispatch. A same-session retry sends only
the retry correction and new user inputs.

Restarted runs reuse the source run's exact workflow snapshot and config-set
name. Persisted role sessions are copied per role with the same backend session
id and static-delivery fingerprints, but their per-run input watermark resets so
the restart sequence `0` is delivered once. Copied sessions use exact supplied
session semantics: if the backend cannot load the recorded session, execution
fails and Cowboy does not create a replacement or replay role/task contracts.
Nested `action.workflow` runs apply the same rule recursively to their own
snapshots and role sessions.

Reuse requires both an equal `task.key` and an equal fingerprint of
`task.instructions` plus the `output` specification. Steps such as
`implement` and `revise` therefore import one shared contract definition.
Initial objectives and revision-specific wording belong only in `task.turn`;
stage-specific durable state belongs in `task.recovery_context`. Do not derive
fingerprinted instructions from a step-specific objective, heading, or change
request.

Task keys are scoped to one run and role. Reuse a key when work returns to the
same responsibility (for example `implement` and `revise`), and use distinct
keys for distinct responsibilities such as testing and implementation review.
Do not concatenate `ctx.request`,
`ctx.user_inputs`, a `## User Inputs` heading, or cumulative-input boilerplate
into the Lua prompt; doing so duplicates user direction.

The example workflows use `utils/context.lua::build_agent_prompt(ctx, spec)` to
declare that selected context explicitly:

```lua
local prompt, errors = context.build_agent_prompt(ctx, {
  objective = "Run focused tests for the approved implementation.",
  heading = "Implementation result:",
  require_previous = true,
  fields = { "user_feedback", "plan_doc", "repro_test" },
  evidence = { { name = "implementation", required = true } },
  guidance = { "preserve_user_feedback", "preserve_evidence" },
  instructions = "Run each applicable TODO procedure in plan order.",
})
if not prompt then
  return context.invalid_context_action(ctx, "failed", errors)
end
```

Field and evidence order is deterministic. Optional absent context is omitted,
while a selected valid empty array is rendered as `array(empty)`. Every selected
evidence source requires both its command array and evidence array, even when
the source selection is optional. Both arrays may be explicitly empty, but if
only one is present the builder returns a field-specific non-agent result that
names the missing field and its present partner. Missing or malformed required
context is handled the same way; invalid context is never converted to
placeholder text or sent to the agent. Select only the metadata, artifact
references, evidence sources, body, and reusable guidance needed by the current
stage. Preserve cumulative raw `user_feedback` separately when workflow-control
answers must be shown; never merge reviewer or agent feedback into it.

`ctx.system` is a curated, read-only, best-effort snapshot of the execution
environment (modelled on the identity data `chezmoi` exposes to templates). Any
field that cannot be determined is `nil`; gathering context never fails a step.
Only this fixed allow-list is exposed — the full process environment is
intentionally **not** provided, because environment variables often contain
secrets that would otherwise leak into persisted run records and event logs.

`ctx.prev` has this shape when a previous step completed:

```lua
{
  record_id = "run-...-2",
  step = "implement",
  action = "agent",       -- or "status"
  output = {
    status = "needs_fix",
    fields = { summary = "...", files = { "src/lib.rs" } },
    body = "Markdown details",
    raw = "original parsed value"
  },
  -- Compatibility aliases for snapshotted workflows:
  status = "needs_fix",
  fields = { summary = "...", files = { "src/lib.rs" } },
  body = "Markdown details",
  raw = "original parsed value"
}
```

### `workflow(name, head, config)`

Builds the workflow definition returned by the file.

```lua
return workflow("feature-flow", implement, "Implement and summarize feature requests")
```

Accepted forms:

```lua
workflow("feature-flow", implement)
workflow("feature-flow", implement, "Description")
workflow("feature-flow", implement, { description = "Description" })
workflow("feature-flow", implement, {
  description = "Description",
  config_set = "careful"
})
```

Rules:

- `name` must be non-empty.
- `head` must be a declared step table.
- `description` is optional and used by workflow selection/catalog display.
- `config_set` is optional, must be a nonblank string, and defaults to `default` when omitted.
- All declared steps are compiled; validation rejects an unknown head, unknown roles, unknown transition targets, and empty transition statuses.

### Runtime config sets

The host config defines named runner policies:

```toml
[config_sets.default]
max_steps_per_run = 100
max_visits_per_step = 20
max_retries_per_run = 200
max_retries_per_step = 2

[config_sets.careful]
# Omitted fields independently inherit 100, 20, 200, and 2.
max_retries_per_run = 20
max_retries_per_step = 4
```

The built-in `default` set always exists. Each omitted field inherits its shown
built-in value. Retry limits may be `0`; step and visit limits must be greater
than zero. Blank names and unknown fields are rejected. An unknown workflow
selection fails before a new run is persisted and reports the available sets.

Cowboy persists only the selected set **name** into a new run; effective limits
are resolved from current config on every operation. Resuming or stepping an
existing run after a config edit — including a raised retry budget — applies the
current limits, and a set that was deleted falls back to `default` limits (a
warning is logged; if `default` is also gone, the built-in defaults apply). A
long-lived TUI still needs a restart for **new** runs to pick up config edits.
Retry dispatches are durable and cumulative across the run and across every
visit to the same step id, so a raised limit adds budget without resetting
accounting; initial attempts do not count, and retries consume neither step nor
visit budgets. `StepRetrying` events keep visit-local attempts and a fixed
`max_attempts` computed from both remaining retry ceilings.

This name-only persisted shape is a breaking change with no migration;
pre-existing runs may be discarded. To reset the store, in order: (1) stop all
Cowboy processes; (2) delete the configured `workflow_store` file (default
`${XDG_STATE_HOME:-~/.local/state}/cowboy/workflow.redb`, which may be
configured to a path outside `state_dir`); (3) delete the `<state_dir>/events`
directory (default `${XDG_STATE_HOME:-~/.local/state}/cowboy/events`).

Top-level runner-limit keys from older configs are no longer accepted. Move
them under `[config_sets.default]`.

## Actions

Each `step.run(ctx)` must return exactly one action table created by `action.agent`, `action.command`, `action.status`, `action.wait_for_input`, `action.workflow`, or `action.fail`.

### `action.agent { role, prompt, task, output }`

Runs an ACP-compatible coding agent and parses the agent's YAML-frontmatter response into a step output.

```lua
return action.agent {
  role = developer,
  prompt = "Complete declarative prompt retained for debugging.",
  task = {
    key = "implementation_review",
    instructions = "Review the implementation and classify the result.",
    recovery_context = "Plan doc: docs/plans/change.md",
    turn = "Changes needed:\n- Verify retry recovery.\n\nContext:\nThe prior test failed."
  },
  output = {
    status = { "approved", "rejected" },
    fields = {
      summary = "string",
      comments = {
        type = "array",
        description = "One bullet per required change, in priority order."
      }
    },
    required_fields = { "summary" }
  }
}
```

Fields:

- `role` (required): role table or role id string.
- `prompt` (required): full declarative prompt retained for legacy behavior and
  workflow debugging. For structured actions, the executor sends `task.turn`
  instead.
- `task` (optional): structured prompt-delivery contract.
  - `task.key`: non-empty stable key scoped to the run and role.
  - `task.instructions`: static task instructions.
  - `task.recovery_context`: durable current state needed to recover a fresh
    backend session.
  - `task.turn`: minimal current dispatch, normally only
    `Changes needed:` and `Context:` for backward routes.
- `output` (optional): instructions for expected frontmatter output.
  - `output.status`: either one status string or an array of allowed status strings.
  - `output.fields`: table describing expected fields, keyed by field name. Each entry is either:
    - a plain type string (`"array"`, `"boolean"`, `"number"`, or `"string"`), or
    - a table `{ type = "...", description = "..." }`, where `description` is optional prompt guidance shown to the agent about what to return in that field.
  - `output.required_fields`: array of field names that must be present and non-null in the returned output.

The output spec is prompt guidance. The runtime parses frontmatter and then routes by the returned status; it does not currently enforce a JSON Schema for `fields`.

Backward-routing outputs should provide non-empty `changes_needed` and
`change_context` fields. Revision turns must select those fields from
`ctx.prev.output.fields`; do not include the full plan/specification, previous
body/raw output, unrelated evidence, static role/task instructions, or the
deliverable schema.

The deterministic prompt regression target writes ten UTF-8 files under the
directory named by `COWBOY_PROMPT_CAPTURE_DIR`. Each named file is atomically
replaced so stale captures cannot satisfy comparisons.

### `action.command { program, args, stdin, status_map, timeout_ms }`

Runs one command-line program directly, without a shell. Cowboy passes `program` and `args` to the OS process spawner as an explicit argument vector; it does not interpret quotes, variables, pipes, redirects, globs, or command substitution.

```lua
return action.command {
  program = "git",
  args = { "status", "--short" },
  status_map = {
    ["0"] = "clean",
    ["1"] = "dirty",
    ["_"] = "failed",
  },
  timeout_ms = 5000
}
```

Fields:

- `program` (required): non-empty executable name or path.
- `args` (optional): array of string arguments; defaults to `{}`.
- `stdin` (optional): UTF-8 string of at most 64 KiB, sent exactly as supplied before closing the input pipe. Omit it for closed stdin. Cowboy writes the input while draining output. A write error is reported in `stdin_error` and makes `success` false. Cowboy preserves the child's nonzero exit routing and uses the catch-all for a zero exit with a write error. Cowboy does not copy stdin into command result fields, but a program may echo it in its output.
- `status_map` (optional): table mapping an exit code (integer or numeric-string key) to the output status used for that code. The catch-all `"_"` key covers any exit code without an exact match, plus spawn errors and timeouts, which have no exit code. Defaults to `{ ["0"] = "success", ["_"] = "failed" }`. A `status_map` missing a `"_"` entry falls back to `"failed"` for unmatched codes.
- `timeout_ms` (optional): positive integer wall-clock deadline covering spawn, stdin delivery, parent exit, and full stdout/stderr drain. If execution outlasts the deadline, `success = false` and `timed_out = true` even if the parent exited with code 0. Captured prefixes remain available for diagnostics. A custom `"_" = "success"` can route a timeout to `success`, so use the execution fields or the checked command output helper before consuming the output. On Unix Cowboy starts a separate process group and kills it on timeout, capture failure, or cancellation, including descendants that inherited pipes. On Windows Cowboy kills the direct child on timeout or cancellation but cannot guarantee descendant termination.

The host config can restrict programs with top-level `allowed_cmds`, for example
`allowed_cmds = ["git", "cargo", "/usr/bin/printf"]`. Omitting it allows all
commands; an empty list denies all. Matching is exact and case-sensitive against
`program`, before executable resolution: no glob, basename, path normalization,
or argument matching is performed. A denied command fails the step before
spawning a process, rather than producing a command output or using `status_map`.
The same policy applies to child workflows but not ACP agent startup or agent
commands. Allowed programs can still launch other processes; this is not a
sandbox. Restart Cowboy to pick up changes to this policy.

The command runs from `RuntimeConfig.cwd` and uses the configured environment
allowlist. Cowboy clears the child
environment, then copies only names from top-level `allowed_env` that are
present in Cowboy's process when the command starts. Omitting the key preserves
the compatibility default (`PATH`, `PATHEXT`, `SystemRoot`, `USERPROFILE`,
`LOCALAPPDATA`, `APPDATA`, `TEMP`, `TMP`, and `HOME`); explicit `allowed_env = []`
forwards nothing. Cowboy does not synthesize missing values, and every other
ambient variable remains removed. There is no workflow-authored environment
override.

ACP backend children use the same global list plus the selected
`[[agents]].allowed_env` list. Per-agent names are additive and cannot remove a
global name. Selection, request-topic generation, role turns, retries,
reconnect/recovery, and workflow improvement all use this policy. Multiple
roles selecting one named agent share that agent's policy; configure separate
agent entries for distinct policies. For example:

```toml
allowed_env = ["PATH", "COWBOY_EXAMPLE_GLOBAL_CA"]

[[agents]]
name = "planner"
command = "copilot"
args = ["--acp"]
allowed_env = ["COWBOY_EXAMPLE_PLANNER_TOKEN"]

[agents.model]
id = "planner-model"
provider = "configured-provider"
```

Security warning: `action.command` is not a sandbox. Use it only for trusted
workflows and trusted commands. The child process still runs as the Cowboy OS
user from `RuntimeConfig.cwd`; it can read or write files and use any network
resources available to the Cowboy process, even though Cowboy does not invoke
a shell and sanitizes environment/stdin. Explicitly allow-list required
authentication and tool variables; each allowed name exposes its current value
to the selected child.

The completed `StepOutput.fields` contains:

- `program`, `args`
- `success`
- `exit_code` (`null` for spawn errors or signal-only exits)
- `stdout`, `stderr`
- `timed_out`
- `stdout_truncated`, `stderr_truncated` (capture limit exceeded)
- `stdout_incomplete`, `stderr_incomplete` (EOF not observed; for example, timeout)
- `spawn_error` when the process could not be started

Captured stdout and stderr are bounded. The truncation flags report capture-limit overflow; the incomplete flags report a stream stopped before EOF. `StepOutput.body` is stdout on success; on failure it is stderr when present, otherwise stdout, otherwise the spawn error or timeout text.

Command `program`, `args`, captured stdout, and captured stderr are persisted in the step output so later workflow steps can read them through `ctx.prev.fields`. `program` is persisted too and may expose an absolute or private path; prefer bare executable names or non-sensitive paths when persisted run records may be shared. Do not put secrets, tokens, personal data, private local paths, or proprietary content in command metadata or command output.

Route both success and failure statuses when the workflow should continue after command execution:

```lua
run_tests:on("success", summarize)
run_tests:on("failed", diagnose)
```

### `action.delay { duration_ms, status, fields }`

Waits for a positive integer duration in milliseconds, up to 24 hours, then
completes with the given `status` (defaults to `"success"`) and optional
`fields`. Use a normal transition to continue after the delay.

```lua
local backoff = step("backoff")
backoff.run = function(ctx)
  return action.delay {
    duration_ms = 1000,
    status = "retry",
    fields = { requested_at_unix_ms = ctx.now_unix_ms },
  }
end
backoff:on("retry", retry_step)
```

Cowboy saves the delay and its start time before waiting. If execution is
interrupted, resuming the same run waits only for the time remaining, or
completes immediately if the deadline has passed. The delay uses one step
visit across resumes. A backward clock adjustment caps the remaining wait
at the configured duration. A running Cowboy process waits for the timer.
After an interruption, resume the run to continue it.

### `cowboy.command.output(previous, options)`

Pass `ctx.prev` to get stdout and stderr from a successful command with complete,
untruncated output on both streams. The optional `max_stdout_bytes` and
`max_stderr_bytes` fields set independent nonnegative limits on the returned text.

Success returns `{ ok = true, value = { stdout = ..., stderr = ... } }`.
Failure returns `{ ok = false, error = code }`. The codes are `invalid_result`,
`invalid_options`, `timed_out`, `command_failed`, and a stream-specific
`stdout_*` or `stderr_*` code ending in `truncated`, `incomplete`, or
`too_large`. Read `ctx.prev.fields.stdout` and `ctx.prev.fields.stderr`
for diagnostics from a failed command.

### `cowboy.json.decode(text)` and `cowboy.json.encode(value)`

Both functions return a result table. Success returns `{ ok = true, value = ... }`.
Invalid input returns `{ ok = false, error = "reason" }` so the step can choose
how to handle it. Check `result.ok` before using `result.value`. Workflows that
previously used the raw return value from `decode` must read `result.value` after
checking `result.ok`.

`decode` accepts a JSON string and produces Lua strings, booleans, numbers,
arrays (1-based tables), and objects (string-keyed tables). JSON `null` is the
distinct `cowboy.json.null` sentinel, including inside arrays and objects.
Passing that sentinel in `action.status` fields persists JSON `null`. Lua `nil`
removes a table entry. Only decode complete, untruncated output from a successful
command. Decode returns an error for invalid JSON, trailing content, inputs
over 64 KiB, or nesting over 64 levels.

Decoded empty objects remain objects (`{}`), distinct from empty arrays (`[]`),
including when nested in status fields and passed to subsequent steps. JSON
`null` in `ctx.prev.fields` remains `cowboy.json.null` across persisted steps;
ordinary request/context nulls retain their Lua `nil` behavior. Ordinary
workflow-authored empty Lua tables retain their existing array interpretation.
JSON integers outside Lua's signed 64-bit range are rejected instead of rounded;
floating-point numbers with magnitude above 2^53 are rejected.

`cowboy.json.encode(value)` produces compact UTF-8 JSON with object keys sorted
at every level. It encodes strings, booleans, supported numbers, `nil`,
`cowboy.json.null`, and tables. Tables with string keys become objects. Tables
with consecutive integer keys starting at 1 become arrays. Decoded empty
objects stay objects. A plain empty Lua table encodes as `[]`. Use
`cowboy.json.decode("{}").value` to obtain an empty object, which can then be
populated with string keys.

Encoding returns an error for unsupported values, mixed or sparse table keys,
invalid UTF-8, non-finite floats, or floats with magnitude above 2^53.
The same 64 KiB and 64-level limits apply to encoded output.

```lua
local fetch = step("fetch")
fetch.run = function(ctx)
  return action.command { program = "gh", args = { "api", "repos/OWNER/REPO/issues/123" } }
end

local decode = step("decode")
decode.run = function(ctx)
  local output = cowboy.command.output(ctx.prev)
  if not output.ok then
    return action.fail { reason = output.error }
  end

  local result = cowboy.json.decode(output.value.stdout)
  if not result.ok then
    return action.fail { reason = result.error }
  end

  local issue = result.value
  return action.status {
    status = "success",
    fields = { number = issue.number, title = issue.title, milestone = issue.milestone }
  }
end

local consume = step("consume")
consume.run = function(ctx)
  return action.status { status = "success", fields = { issue = ctx.prev.fields } }
end

fetch:on("success", decode)
decode:on("success", consume)
return workflow("issue-example", fetch)
```

### `action.status { status, fields, body }`

Completes the step immediately without calling an agent.

```lua
return action.status {
  status = "success",
  fields = {
    summary = "Nothing to do",
    files = {}
  },
  body = "The request was already satisfied."
}
```

Fields:

- `status` (required): routing status string.
- `fields` (optional): JSON-compatible Lua value exposed as `ctx.prev.fields`; omitted fields become `null`.
- `body` (optional): Markdown/prose exposed as `ctx.prev.body`; omitted body becomes `""`.

Use this for deterministic branching, summaries, adapters around previous output, and final terminal records.

### `action.wait_for_input { id, message, choices, status, fields }`

Pauses the run until trusted external input arrives. When input is provided, the runtime completes the wait-for-input action into a normal step record. The following step receives `ctx.prev.action == "wait_for_input"`, `ctx.prev.status == "provided"` unless overridden, and `ctx.prev.fields.input` plus any fields supplied on the wait action.

Internally, the waiting run stores prompt metadata plus a durable `ResumeCallback` descriptor. When trusted external input arrives, the runtime validates the input id and finite choices, dispatches the registered callback by kind, and applies the resulting wait-for-input `StepRecord` through normal status-based routing. The supplied value is a hint, not proof that an external approval or condition is satisfied; route to a follow-up step that rechecks the authoritative condition.

```lua
local ask_scope = step("ask_scope")
ask_scope.run = function(ctx)
  return action.wait_for_input {
    id = "scope",
    message = "Should Cowboy update docs only or code and docs?",
    choices = { docs = "Update only the docs", ["code-and-docs"] = "Update code and docs" },
    fields = { source = "triage" }
  }
end

local route_scope = step("route_scope")
route_scope.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  return action.status {
    status = tostring(fields.input),
    fields = { scope = fields.input, source = fields.source }
  }
end

ask_scope:on("provided", route_scope)
```

Fields:

- `id` (required): stable input id used for validation and UI/event display.
- `message` (required): text shown to the user or trusted external system.
- `choices` (optional): finite allowed input values, given as a table mapping each accepted input key to a human-readable description (e.g. `{ yes = "Approve the release", no = "Reject the release" }`). If present, values outside the key set are rejected; each accepted choice carries both its key and description to the UI/event display.
- `status` (optional): output status for the completed wait-for-input record; defaults to `"provided"`.
- `fields` (optional): structured fields copied into the completed wait-for-input output before `fields.input` is merged.

Always route the wait-for-input step's `provided` status to a follow-up step that reads `ctx.prev.fields.input`; otherwise the workflow will keep pausing on every visit.

### `action.fail { reason }`

Marks the run failed immediately.

```lua
return action.fail { reason = "Cannot continue without a repository checkout." }
```

Fields:

- `reason` (required): human-readable failure reason.

`fail` does not create a step output record and does not use transitions.


### `action.workflow { workflows }`

Invokes one or more catalog workflows as durable child runs. This is a
**breaking API**: `workflows` is required; the legacy top-level `workflow` and
`request` properties are rejected. Existing workflow files and persisted snapshots
using the singular form must be updated or replaced; old child-input callbacks
are not migrated.

```lua
return action.workflow {
  workflows = {
    { id = "security", workflow = "review/security", request = ctx.request },
    { id = "quality", workflow = "review/quality", request = ctx.request },
  },
}
```

`workflows` is a non-empty, dense list of branch tables; even a single child
uses this list. Each branch requires a unique, non-blank `id`, a non-blank
catalog `workflow` id (as shown by `/workflows`), and a string `request`,
preserved byte-for-byte. All declared children run concurrently; there is no
per-action concurrency option, throttle, or branch-count ceiling. Children
share the runtime cwd rather than isolated working directories, so simultaneous
edits can conflict.

Each branch is a normal durable `WorkflowRun` using the catalog, store, locks,
agent factory, config-set resolution, runner, event bus, retry policy, and
cancellation path of a top-level run. A durable branch manifest is persisted
before side effects. Child ids deterministically include the branch id, so
retries, resume, and process interruption reuse each branch. Snapshots,
restart, and lineage reuse also apply independently per branch. Restarting a
failed parent also inherits existing child snapshots and sessions from its
retained, uncommitted batch, including children still running or waiting for
input. Top-level restart remains restricted to completed or failed runs.
Direct and indirect workflow-call cycles are rejected before a child lock is
acquired.

All branches run to a terminal state or input wait. If several branches wait,
the parent exposes exactly one pending prompt at a time in declaration order;
the advertised, namespaced parent input id must be supplied and is forwarded to
its matching child. Siblings are not detached: the action waits for every
branch before producing its one aggregate parent record. Parent lifecycle
progress identifies the branch, child run, and execution state.

The aggregate output always has `fields.results.<id>` for every branch:

```text
{ child_run_id, state, output = { status, fields, body, raw } }
```

A terminal child output is preserved in full. A failed child gets a normalized
`output` with its reason; `state` remains the child lifecycle state. The
aggregate output status is `"completed"` when every child lifecycle state is
`Completed`, regardless of their domain output statuses; otherwise it is
`"failed"` if any child is `Failed`, or `"cancelled"` if any child is
`Cancelled`. A child that exhausts its retry budget contributes a failed result
immediately, so the parent can follow its `"failed"` transition without an extra
resume. Other execution or infrastructure errors are surfaced after sibling
branches settle; persisted child runs remain available for recovery.
Therefore transitions route on aggregate lifecycle status, while
the next step evaluates each child's domain result through
`ctx.prev.fields.results`.


## Transitions

Transitions route completed `agent`, `command`, `status`, `workflow`, or provided `wait_for_input` step outputs by status.

```lua
implement:on("success", finish)
implement:on("failed", failed)
implement:on("needs_fix", fix)
```

Rules:

- Use `step:on(status, target_step)` after both steps have been declared.
- `status` must be a non-empty string.
- `target_step` can be a step table or step id string.
- Validation rejects unknown target steps.
- If a completed step declares no transitions at all, it is terminal: the workflow completes with whatever status the step returned (a caller can inspect that domain status in the child's aggregate result).
- If a completed step declares transitions and returns `success` without an explicit `success` transition, the workflow completes.
- If a completed step declares transitions and returns any other status without a matching transition, the run errors with an unknown runtime transition.
- `wait_for_input` and `fail` are run-state changes, not completed step outputs, so transition tables are not consulted when they initially block or fail the run. The completed wait-for-input record produced after an input is routed by its output status.

A common pattern is to normalize agent outputs into terminal status steps:

```lua
implement:on("success", finish)
implement:on("failed", failed)
implement:on("needs_fix", needs_fix)
```

## Scoped `require`

Cowboy replaces Lua's normal `require` with a workflow-root-scoped loader.

```lua
-- main.lua
local roles = require("roles.lua")
local steps = require("steps/implementation.lua")

local implement = steps.implement(roles.developer)
return workflow("modular", implement)
```

```lua
-- roles.lua
return {
  developer = role("developer", "Implement the requested change.")
}
```

Rules:

- Paths are relative to the workflow root, not to the importing file.
- Absolute paths, empty paths, and `..` parent-directory segments are rejected.
- `./` segments are normalized away.
- Required files are evaluated and may return any Lua value.
- Loaded sources are captured in the workflow source snapshot so resumed runs use the same source bundle.
- The sandbox only exposes allowlisted pure helpers (`assert`, `error`, `ipairs`, `next`, `pairs`, `select`, `tonumber`, `tostring`, `type`, selected `string.*`, and selected `table.*`) plus Cowboy's workflow API.

## Agent frontmatter output expectations

Agent responses must begin with YAML frontmatter. A Markdown body may follow the
closing delimiter, but should normally be empty.

```markdown
---
status: success
summary: Implemented workflow docs
files:
  - docs/workflow-authoring.md
---
```

Parsing rules:

- The first non-whitespace characters must be `---` followed by a newline.
- The frontmatter must be a YAML mapping.
- `status` must be a string. `$status` is accepted as a legacy alias if `status` is absent.
- Every non-status frontmatter key becomes part of `ctx.prev.fields`.
- The body after the closing `---` is trimmed and stored as `ctx.prev.body`.
- The full raw response is stored as `ctx.prev.raw`.

When you specify `action.agent.output`, Cowboy appends delivery instructions like this to the agent prompt:

```markdown
## Deliverable Format

Your response MUST begin with valid YAML frontmatter. A Markdown body may follow
the closing delimiter, but should normally be empty.

Allowed status values: success, failed, needs_fix

Frontmatter fields:
- status: routing status string
- summary: string
- files: array

Return only the workflow result required by this contract. Include `status`,
required fields, and optional fields needed by the next step. Omit undeclared,
redundant, empty, and null fields. Keep values short without dropping exact
paths, commands, evidence, errors, or other correctness-critical details. Use a
body only when essential information cannot fit the declared fields, and do not
repeat the task, reasoning, logs, command output, or file contents there.
```

Design statuses as workflow-routing values, not prose. Put necessary
human-readable detail in declared fields. The trimmed body remains available as
`ctx.prev.body` when a body is genuinely needed.

## Complete examples

### Minimal deterministic workflow

```lua
local start = step("start")
start.run = function(ctx)
  return action.status {
    status = "success",
    fields = {
      summary = "Completed without agent work",
      request = ctx.request
    },
    body = "No additional work was required."
  }
end

return workflow("minimal", start, "Immediate success workflow")
```

Because `start` returns `success` and has no `success` transition, the run completes.

### Agent implementation workflow

```lua
local developer = role("developer", {
  instructions = [[You are a careful Rust engineer. Keep changes focused and verify behavior.]]
})

local implement = step("implement", { role = developer })
implement.run = function(ctx)
  return action.agent {
    role = developer,
    prompt = [[Implement the user's request in the current project.

Request:
]] .. tostring(ctx.request) .. [[

Return status success when complete, failed when blocked, or needs_fix when follow-up work is required.]],
    output = {
      status = { "success", "failed", "needs_fix" },
      fields = {
        summary = "string",
        files = "array"
      }
    }
  }
end

local finish = step("finish")
finish.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  return action.status {
    status = "success",
    fields = {
      summary = fields.summary or "Workflow completed",
      files = fields.files or {}
    },
    body = ctx.prev and ctx.prev.body or ""
  }
end

local failed = step("failed")
failed.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  return action.fail {
    reason = fields.summary or "Workflow failed"
  }
end

local needs_fix = step("needs_fix")
needs_fix.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  return action.fail {
    reason = fields.summary or "Workflow needs follow-up fixes"
  }
end

implement:on("success", finish)
implement:on("failed", failed)
implement:on("needs_fix", needs_fix)

return workflow("developer-flow", implement, {
  description = "Single-agent implementation workflow with explicit terminal run states"
})
```

### Wait-for-input branching workflow

```lua
local triage = step("triage")
triage.run = function(ctx)
  return action.wait_for_input {
    id = "intent",
    message = "What kind of work is this?",
    choices = { feature = "New feature work", bug = "Bug fix", docs = "Documentation only" }
  }
end

local route = step("route")
route.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  local value = tostring(fields.input)
  return action.status {
    status = value,
    fields = { intent = value }
  }
end

local feature = step("feature")
feature.run = function(ctx)
  return action.status { status = "success", fields = { lane = "feature" } }
end

local bug = step("bug")
bug.run = function(ctx)
  return action.status { status = "success", fields = { lane = "bug" } }
end

local docs = step("docs")
docs.run = function(ctx)
  return action.status { status = "success", fields = { lane = "docs" } }
end

triage:on("provided", route)
route:on("feature", feature)
route:on("bug", bug)
route:on("docs", docs)

return workflow("triage", triage, "Ask the user once, then route by input")
```

### Modular workflow with scoped `require`

```lua
-- roles.lua
return {
  developer = role("developer", "Implement focused code changes."),
  reviewer = role("reviewer", "Review for correctness and maintainability.")
}
```

```lua
-- steps/review.lua
return function(reviewer)
  local review = step("review", { role = reviewer })
  review.run = function(ctx)
    local summary = ctx.prev and ctx.prev.fields and ctx.prev.fields.summary or ""
    return action.agent {
      role = reviewer,
      prompt = "Review the previous result. Summary: " .. tostring(summary),
      output = {
        status = { "approved", "rejected" },
        fields = {
          summary = "string",
          comments = "array"
        }
      }
    }
  end
  return review
end
```

```lua
-- main.lua
local roles = require("roles.lua")
local make_review = require("steps/review.lua")

local implement = step("implement", { role = roles.developer })
implement.run = function(ctx)
  return action.agent {
    role = roles.developer,
    prompt = "Implement: " .. tostring(ctx.request),
    output = {
      status = { "success", "failed" },
      fields = {
        summary = "string",
        files = "array"
      }
    }
  }
end

local review = make_review(roles.reviewer)

local failed = step("failed")
failed.run = function(ctx)
  local fields = (ctx.prev and ctx.prev.fields) or {}
  return action.fail { reason = fields.summary or "Implementation failed" }
end

implement:on("success", review)
implement:on("failed", failed)
review:on("approved", step("finish", {
  run = function(ctx)
    return action.status {
      status = "success",
      fields = (ctx.prev and ctx.prev.fields) or {}
    }
  end
}))
review:on("rejected", implement)

return workflow("modular-review", implement, "Implement, review, and loop on rejection")
```

For larger workflows, prefer declaring named steps before transitions instead of creating inline target steps; named locals make validation failures and charts easier to read.
