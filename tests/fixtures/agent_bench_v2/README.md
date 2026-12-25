# Held-out synthetic agent tasks, second corpus

This independent archive-vault fixture has ten source modules, external
configuration/runbooks and an original smoke suite. Only copy `workspace/`
to an agent-controlled disposable checkout. Supply one prompt from
`tasks.json`; keep the oracle files outside the checkout and agent context.
Use fresh copies for each task and arm, with the identical pinned baseline,
model, instructions and environment controls. After the agent stops, validate
a separate copy of its result with the original smoke tests and selected
oracle as `tests/heldout.rs`.

See [the first corpus's protocol](../agent_bench/README.md) and
`scripts/bench-agent.py` for trace format, paired comparison and limitations.
Freeze this corpus before evaluation. Once used to tune retrieval/guidance,
it is no longer held out. This is workflow smoke evidence, not a large-repo
or statistically significant benchmark.
