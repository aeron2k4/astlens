#!/usr/bin/env python3
"""Analyze explicit, independently captured agent benchmark JSONL traces.

This is a trace analyzer, not an agent runner or a direct MCP latency benchmark.
It never reads an agent's private sessions. See tests/fixtures/agent_bench/README.md.
"""
import argparse
import collections
import json
import pathlib
import re
import statistics
import sys

DIGEST = re.compile(r"^[0-9a-f]{64}$")
MATCHED = (
    "task", "trial", "model", "reasoning", "fixture_sha256", "prompt_sha256",
    "common_instructions_sha256", "environment_sha256", "oracle_sha256",
    "tool_access_profile", "token_method",
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(value):
    return isinstance(value, str) and DIGEST.fullmatch(value) is not None


def integer(value):
    return type(value) is int and value >= 0


def path_ok(path):
    return (isinstance(path, str) and path and "\\" not in path
            and not path.startswith("/") and all(p not in ("", ".", "..") for p in path.split("/")))


def read_trace(path):
    events = []
    for number, line in enumerate(pathlib.Path(path).read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
            require(isinstance(entry, dict), "entry must be an object")
            events.append(entry)
        except ValueError as error:
            raise ValueError(f"{path}:{number}: {error}") from error
    return events


def validate_meta(meta):
    require(meta.get("schema") == 1, "unsupported trace schema")
    require(meta.get("arm") in ("baseline", "candidate"), "invalid arm")
    require(meta.get("t_ms") == 0, "run_start must have t_ms=0")
    for key in MATCHED + ("astlens_version", "strategy"):
        v = meta.get(key)
        require(integer(v) if key == "trial" else isinstance(v, str) and bool(v),
                f"missing or invalid metadata: {key}")
        if key.endswith("_sha256"):
            require(digest(v), f"invalid digest: {key}")
    method = meta["token_method"]
    require(method == "estimate:bytes/4" or method.startswith("measured:") and len(method) > 9,
            "token_method must label bytes/4 estimate or a measured tokenizer")


def validate_result(event, method):
    require(type(event.get("ok")) is bool, "tool_result.ok must be a boolean")
    if method == "estimate:bytes/4":
        require(integer(event.get("output_bytes")), "explicit tool output byte count required")
    else:
        require(integer(event.get("output_tokens")), "explicit measured token count required")
    changes = event.get("changes")
    require(isinstance(changes, list), "tool_result.changes must record observed file deltas")
    for c in changes:
        require(isinstance(c, dict) and path_ok(c.get("path")), "invalid change path")
        require("before" in c and "after" in c and (c["before"] is None or digest(c["before"]))
                and (c["after"] is None or digest(c["after"])), "invalid change hashes")
    if event.get("read_spans") is not None:
        require(isinstance(event["read_spans"], list), "read_spans must be a list or null")
        for span in event["read_spans"]:
            require(isinstance(span, dict) and path_ok(span.get("path")), "invalid span path")
            lo, hi = span.get("start"), span.get("end")
            require(integer(lo) and integer(hi) and 1 <= lo <= hi, "invalid inclusive span")


def union_insert(ranges, lo, hi):
    """Merge line ranges and return count already covered (no per-line storage)."""
    overlap = sum(max(0, min(hi, b) - max(lo, a) + 1) for a, b in ranges)
    merged = []
    for a, b in sorted(ranges + [(lo, hi)]):
        if merged and a <= merged[-1][1] + 1:
            merged[-1] = (merged[-1][0], max(merged[-1][1], b))
        else:
            merged.append((a, b))
    ranges[:] = merged
    return overlap


def summarize(events):
    require(len(events) >= 2, "empty or incomplete trace")
    meta, end = events[0], events[-1]
    require(meta.get("event") == "run_start" and end.get("event") == "run_end",
            "trace requires run_start and run_end")
    validate_meta(meta)
    previous_t = 0
    pending = {}
    calls = []
    seen_ids = set()
    changed = []
    all_calls = collections.Counter()
    read_keys = set()
    covered = collections.defaultdict(list)
    repeated_reads = repeated_before_edit = overlap_calls = missing_spans = 0
    overlap_lines = 0
    read_loop = longest_loop = longest_pre_edit = 0
    first_edit_at = first_edit_call_index = None
    output_tokens = 0
    for idx, event in enumerate(events):
        t = event.get("t_ms")
        require(integer(t) and t >= previous_t, f"event {idx}: nonmonotonic timestamp")
        previous_t = t
        if idx in (0, len(events) - 1):
            continue
        event_type = event.get("event")
        ident = event.get("id")
        require(isinstance(ident, str) and bool(ident), f"event {idx}: missing tool id")
        if event_type == "tool_call":
            require(ident not in seen_ids,
                    f"duplicate call id {ident}")
            name, kind, args = event.get("name"), event.get("kind"), event.get("args")
            require(isinstance(name, str) and name and kind in ("read", "edit", "test", "other")
                    and isinstance(args, dict), f"invalid tool call {ident}")
            call = dict(event, index=idx)
            pending[ident] = call
            seen_ids.add(ident)
            calls.append(call)
            all_calls[name] += 1
            if kind == "read":
                read_loop += 1
                longest_loop = max(longest_loop, read_loop)
                if first_edit_at is None:
                    longest_pre_edit = max(longest_pre_edit, read_loop)
                key = (name, json.dumps(args, sort_keys=True, separators=(",", ":"), ensure_ascii=False))
                if key in read_keys:
                    repeated_reads += 1
                    if first_edit_at is None:
                        repeated_before_edit += 1
                read_keys.add(key)
            else:
                read_loop = 0
        elif event_type == "tool_result":
            require(ident in pending, f"result without pending call {ident}")
            call = pending.pop(ident)
            validate_result(event, meta["token_method"])
            if meta["token_method"] == "estimate:bytes/4":
                output_tokens += (event["output_bytes"] + 3) // 4
            else:
                output_tokens += event["output_tokens"]
            delta = [c for c in event["changes"] if c["before"] != c["after"]]
            if delta:
                # Filesystem observation, not the model's plan or tool name,
                # determines first edit. Tests-first is a legitimate edit.
                if first_edit_at is None:
                    first_edit_at = t
                    first_edit_call_index = call["index"]
                    first_edit_result_index = idx
                changed.extend(c["path"] for c in delta)
                read_keys.clear()
                covered.clear()
                read_loop = 0
            elif call["kind"] == "read":
                spans = event.get("read_spans")
                if spans is None:
                    missing_spans += 1
                else:
                    # Compare with earlier results only; overlapping windows
                    # within one result are merged first, not counted as rereads.
                    current = collections.defaultdict(list)
                    for span in spans:
                        union_insert(current[span["path"]], span["start"], span["end"])
                    overlap = sum(union_insert(covered[p], lo, hi)
                                  for p, ranges in current.items() for lo, hi in ranges)
                    overlap_lines += overlap
                    overlap_calls += bool(overlap)
        else:
            raise ValueError(f"unsupported event {event_type!r}")
    require(not pending, f"trace has incomplete calls: {sorted(pending)}")
    acceptance = end.get("acceptance")
    require(isinstance(acceptance, dict) and type(acceptance.get("passed")) is bool
            and integer(acceptance.get("test_exit_code"))
            and digest(acceptance.get("final_diff_sha256"))
            and digest(acceptance.get("oracle_result_sha256")), "missing independent acceptance evidence")
    tests = acceptance.get("tests")
    require(isinstance(tests, list) and tests
            and all(isinstance(test, dict) and isinstance(test.get("name"), str) and test["name"]
                    and type(test.get("passed")) is bool for test in tests), "missing named acceptance tests")
    require(len({test["name"] for test in tests}) == len(tests), "duplicate acceptance test")
    require(acceptance["passed"] == (acceptance["test_exit_code"] == 0 and all(test["passed"] for test in tests)),
            "contradictory acceptance evidence")
    pre_edit = [c for c in calls if first_edit_at is None or
                (c["index"] < first_edit_result_index and c["index"] != first_edit_call_index)]
    return {
        "meta": {k: meta[k] for k in MATCHED + ("arm", "astlens_version", "strategy")},
        "acceptance": acceptance,
        "metrics": {
            "time_to_first_edit_ms": first_edit_at,
            "calls_before_first_edit": len(pre_edit),
            "reads_before_first_edit": sum(c["kind"] == "read" for c in pre_edit),
            "longest_read_streak_before_edit": longest_pre_edit,
            "longest_read_streak": longest_loop,
            "repeat_read_calls_before_edit": repeated_before_edit,
            "repeat_read_calls": repeated_reads,
            "overlapping_read_calls_observed": overlap_calls,
            "overlapping_lines_observed": overlap_lines,
            "read_results_without_spans": missing_spans,
            "tool_calls": len(calls),
            "tool_calls_by_name": dict(sorted(all_calls.items())),
            "tool_output_tokens": output_tokens,
            "elapsed_ms": end["t_ms"],
            "changed_paths": sorted(set(changed)),
        },
    }


def compare(summaries):
    grouped = collections.defaultdict(dict)
    for summary in summaries:
        meta = summary["meta"]
        key = (meta["task"], meta["trial"])
        require(meta["arm"] not in grouped[key], f"duplicate arm for {key}")
        grouped[key][meta["arm"]] = summary
    pairs = []
    fields = (
        "time_to_first_edit_ms", "calls_before_first_edit", "reads_before_first_edit",
        "longest_read_streak_before_edit", "longest_read_streak",
        "repeat_read_calls_before_edit", "repeat_read_calls",
        "tool_calls", "tool_output_tokens", "elapsed_ms",
    )
    for key, arms in sorted(grouped.items()):
        require(set(arms) == {"baseline", "candidate"}, f"missing paired arm for {key}")
        a, b = arms["baseline"], arms["candidate"]
        require(all(a["meta"][k] == b["meta"][k] for k in MATCHED), f"unmatched experiment metadata for {key}")
        require({t["name"] for t in a["acceptance"]["tests"]} == {t["name"] for t in b["acceptance"]["tests"]},
                f"unmatched acceptance tests for {key}")
        both_pass = a["acceptance"]["passed"] and b["acceptance"]["passed"]
        deltas = {}
        for field in fields:
            old, new = a["metrics"][field], b["metrics"][field]
            deltas[field] = (new - old if old is not None and new is not None else None)
        pairs.append({"task": key[0], "trial": key[1], "baseline": a, "candidate": b,
                      "both_pass": both_pass, "candidate_minus_baseline": deltas})
    valid = [p for p in pairs if p["both_pass"]
             and p["baseline"]["metrics"]["time_to_first_edit_ms"] is not None
             and p["candidate"]["metrics"]["time_to_first_edit_ms"] is not None]
    medians = {field: statistics.median(p["candidate_minus_baseline"][field] for p in valid)
               for field in fields} if valid else {}
    return {"pairs": pairs, "completed_pairs": len(pairs), "both_pass_pairs": sum(p["both_pass"] for p in pairs),
            "comparable_speed_pairs": len(valid), "paired_median_candidate_minus_baseline": medians,
            "note": ("Descriptive paired results, not a statistical significance claim. "
                     "Speed aggregates only paired passes with observed edits. "
                     "Read overlap is a lower bound if any returned spans were unavailable; "
                     "token totals cover tool outputs only, not prompt/reasoning/agent tokens.")}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("traces", nargs="+", help="explicit JSONL trace files")
    parser.add_argument("--compare", action="store_true", help="require matched baseline/candidate pairs")
    args = parser.parse_args(argv)
    try:
        summaries = [summarize(read_trace(path)) for path in args.traces]
        result = compare(summaries) if args.compare else summaries
        print(json.dumps(result, indent=2, ensure_ascii=False))
    except (ValueError, OSError) as error:
        print(f"bench-agent: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
