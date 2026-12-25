# Task-first agent benchmark

This small synthetic held-out corpus exercises an error-string regression,
a cross-file change, and a plain-text configuration/documentation change.
It is a **smoke test for agent workflows**, not a representative large-repo
benchmark or an MCP latency benchmark. Do not tune retrieval against these
tasks and continue to call them held out; freeze the tasks before running.
Follow with frozen real-repository tasks for claims about large projects.

## Paired experiment

For each task in `tasks.json`:

1. Record a digest of the exact original fixture bytes and reset a fresh,
   independent copy of `workspace/` for each arm. Initialize Git and commit
   the baseline. The assistant receives only its workspace and that task's
   `prompt`; the oracle stays outside the agent's workspace/context.
2. Use the same model/version, reasoning, common instructions, available
   non-treatment tools, task prompt, machine/resource budget and cache state.
   Change only the astlens treatment (pinned binary, exposed MCP tool schema
   and its built-in guidance). Do not coach one arm with solution-specific
   hints. Alternate order where possible, use one process/build at a time
   on memory-constrained machines, and record trial IDs. The baseline must
   be a real pinned release, and expose only the tools it actually has.
3. Capture **explicit** tool-call traces with an instrumented client,
   described below. Start a monotonic elapsed clock before the first call
   (before model planning). End the agent timer when the agent stops, prior
   to independent acceptance validation. A tool call includes shell/test/edit
   calls, not just MCP calls, so shifting actions to grep does not hide them.
4. Preserve the candidate diff. Validate a copy of the final workspace, not
   the live checkout: copy the task's `oracle/<oracle_file>` into
   `tests/heldout.rs` on the copy and run
   `CARGO_BUILD_JOBS=2 cargo test --offline --locked --test smoke --test heldout`.
   Restore the original smoke fixture from pristine source before testing
   if the agent changed it. Do not give the oracle results to the agent
   during the timed run. Keep the validation command, log, exact result and
   final diff digests alongside the trace. Each acceptance test in
   tasks.json and each original smoke test must pass. A missing/no-op edit,
   failed compile, failing test, or missing validation evidence is not a
   successful repair.
5. Run
   `python3 scripts/bench-agent.py --compare baseline.jsonl candidate.jsonl ...`
   (from the astlens repository). Report all pairs, failures, raw medians
   and results; speed aggregates only pairs with both arms passing and
   observed edits. More repeated trials and a predeclared correctness gate
   are needed for statistical claims. Never report descriptive medians from
   a small sample as statistically significant or a direct MCP-only
   benchmark as an agent-level improvement.

## Instrumented runner

Use a fresh Git checkout of a fixture for each run. Configure separate Cargo
target directories even when the fixtures share a crate name; reusing one can
run stale tests from a different arm. A global lock serializes fixture shell
commands, so one Cargo build/test runs at a time. For example, from a coordinator
shell (the metadata file contains the schema fields below):

```sh
CARGO_TARGET_DIR=/tmp/bench-run/target CARGO_BUILD_JOBS=2 \
  python3 scripts/bench-agent-runner.py serve \
  --root /tmp/bench-run/repo --binary /path/to/pinned/astlens \
  --trace /tmp/bench-run/trace.jsonl --meta /tmp/bench-run/meta.json \
  --mailbox /tmp/bench-run/mailbox
```

From another shell, issue `call /tmp/bench-run/mailbox start` immediately before
assigning the agent, then let the agent call `tools`, `mcp TOOL JSON_ARGS` and
`shell KIND COMMAND` with the same runner. The `done` request stops timing;
the coordinator appends `run_end` after its independent oracle. The sibling
`.responses.jsonl` contains actual returned text for fixture-only inspection.
Treat the fixture as the only allowed scope. This harness assumes cooperative
agents and a disposable local fixture, not a security boundary for untrusted
code.

## Trace format (JSONL schema 1)

Trace recorder must own the timer and collect observations rather than asking
the model to estimate them. Use elapsed monotonic milliseconds (nondecreasing
integers). Generate identifiers unique within a run. The analyzer does not
access private session logs. Keep traces and artifacts limited to authorized
disposable benchmark code. Do not place real credentials in tool arguments.

A run starts with one metadata object:

```json
{"event":"run_start","t_ms":0,"schema":1,"task":"invalid-quota","trial":0,"arm":"baseline","model":"the-exact-model","reasoning":"standard","fixture_sha256":"<64 lower-case hex>","prompt_sha256":"<64 lower-case hex>","common_instructions_sha256":"<64 lower-case hex>","environment_sha256":"<64 lower-case hex>","oracle_sha256":"<64 lower-case hex>","tool_access_profile":"mcp+shell","token_method":"estimate:bytes/4","astlens_version":"v0.12.0@<sha>","strategy":"release"}
```

Use deterministic length-delimited sorted path/content hashes for directory
digests, excluding generated artifacts; the same hashing method must be
used in both arms. Hash the actual UTF-8 prompt and common instructions.
The environment digest should identify runner/host configuration, resource
limits and cache policy. Do not include the treatment version in that digest.
The independent oracle digest should identify the acceptance test sources and
validation instructions. The analyzer matches all experimental control
metadata and acceptance test names across a pair; only arm, astlens_version
and strategy may differ.

Capture each actual tool invocation and completion, including failures:

```json
{"event":"tool_call","t_ms":14,"id":"1","name":"search_text","kind":"read","args":{"pattern":"quota"}}
{"event":"tool_result","t_ms":19,"id":"1","ok":true,"output_bytes":123,"changes":[],"read_spans":[{"path":"src/limits.rs","start":7,"end":10}]}
```

Use `kind` read/edit/test/other according to the invocation's actual
purpose, not blanket classification of every shell call as "other". Store
actual arguments in canonical JSON shape; normalize tool names consistently.
For `estimate:bytes/4`, capture exact UTF-8 byte length of the text the
agent actually receives from every tool; the analyzer rounds up each
response's bytes/4. It is a **rough estimate** of tool-output tokens only.
For measured token counts choose `token_method: "measured:<tokenizer/version>"`
and capture actual `output_tokens` for every result, not estimates.
Prompt, reasoning and completion tokens are not included; use separate
model telemetry if available.

For `changes`, include the independently observed tracked fixture-source
deltas resulting from the invocation: `path` (relative, slash-separated),
`before` and `after` content SHA-256 (null for absent/deleted). Compare
file hashes before/after the actual invocation or capture a tracked
Git working-tree diff. Include newly created source/test/docs/config files;
exclude generated files, logs, and benchmark artifacts. A planned patch,
a tool's success string, a no-op write or build artifacts are not edits.
Tests-first is legitimate. A failed invocation can still mutate a file, so
actual observed mutation, not reported success, establishes the first edit.

For `read_spans`, record only lines **actually returned**, inclusive
1-based ranges. For search results, record the returned source ranges;
for outline/signature-only results do not invent whole-body coverage.
Use [] when it is known that no lines were returned; null/omit when
coverage information is unavailable. Overlap counts compare returned
intervals against previous results since the last observed edit, and merge
intra-response windows. They are lower bounds when spans are absent.
Repeated identical read calls compare tool name and canonical JSON
arguments within the same observed workspace revision, separately from
overlap. Consecutive read streaks count adjacent actual call starts, reset
by non-read calls and edits. Calls-before-edit counts call starts before
the first observed edit result, excluding that mutation-producing call;
if no edit occurs, all calls count and time-to-first-edit is null.

Finally, append one run_end event after independent validation, using the
earlier agent-stop timestamp (not the oracle's execution time):

```json
{"event":"run_end","t_ms":10342,"acceptance":{"passed":true,"test_exit_code":0,"tests":[{"name":"smoke::valid_quota_works","passed":true},{"name":"heldout::invalid_explicit_overrides_are_rejected","passed":true}],"final_diff_sha256":"<64 lower-case hex>","oracle_result_sha256":"<64 lower-case hex>"}}
```

The example abbreviates test names; record every original smoke and
held-out test. A compile failure should mark the required tests as not
passed. A timed-out/incomplete tool call must either record a failed
result or be rejected as incomplete by the analyzer. This script is not
a proof of instrumentation honesty: retain raw oracle evidence and diff
and verify observations separately. Unit-test the analyzer without a Rust
build via `python3 -B scripts/bench-agent-test.py`.
