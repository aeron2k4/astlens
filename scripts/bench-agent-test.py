#!/usr/bin/env python3
"""Stdlib-only tests for the explicit agent trace analyzer."""
import copy
import importlib.util
from pathlib import Path
import unittest

SPEC = importlib.util.spec_from_file_location("bench_agent", Path(__file__).with_name("bench-agent.py"))
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)

SHA = "a" * 64


def metadata(arm="baseline", **extra):
    return {
        "event": "run_start", "t_ms": 0, "schema": 1,
        "task": "held-out", "trial": 0, "arm": arm, "model": "model",
        "reasoning": "standard", "fixture_sha256": SHA, "prompt_sha256": SHA,
        "common_instructions_sha256": SHA, "environment_sha256": SHA,
        "oracle_sha256": SHA, "tool_access_profile": "mcp+shell",
        "token_method": "estimate:bytes/4", "astlens_version": "pinned",
        "strategy": arm, **extra,
    }


def call(t, ident, name, kind="read", **args):
    return {"event": "tool_call", "t_ms": t, "id": ident, "name": name, "kind": kind, "args": args}


def result(t, ident, *, changes=None, spans=None, ok=True, output_bytes=9):
    return {"event": "tool_result", "t_ms": t, "id": ident, "ok": ok,
            "changes": changes or [], "read_spans": spans, "output_bytes": output_bytes}


def end(t, passed=True):
    return {"event": "run_end", "t_ms": t, "acceptance": {
        "passed": passed, "test_exit_code": 0 if passed else 1,
        "tests": [{"name": "oracle", "passed": passed}],
        "final_diff_sha256": SHA, "oracle_result_sha256": SHA,
    }}


def span(lo, hi):
    return {"path": "src/lib.rs", "start": lo, "end": hi}


def change(path="src/lib.rs"):
    return {"path": path, "before": SHA, "after": "b" * 64}


class TraceTests(unittest.TestCase):
    def test_duplicate_and_overlapping_reads_ignore_overlap_within_result(self):
        trace = [metadata(), call(1, "1", "read_lines", start=1, end=4),
                 result(2, "1", spans=[span(1, 4), span(2, 3)]),
                 call(3, "2", "read_lines", start=1, end=4), result(4, "2", spans=[span(1, 4)]),
                 call(5, "3", "read_lines", start=3, end=6), result(6, "3", spans=[span(3, 6)]),
                 call(7, "4", "patch", "edit"), result(8, "4", changes=[change()]),
                 call(9, "5", "read_lines", start=1, end=4), result(10, "5", spans=[span(1, 4)]),
                 call(11, "6", "test", "test"), result(12, "6"), end(16)]
        data = bench.summarize(trace)["metrics"]
        self.assertEqual(data["time_to_first_edit_ms"], 8)
        self.assertEqual(data["calls_before_first_edit"], 3)
        self.assertEqual(data["reads_before_first_edit"], 3)
        self.assertEqual(data["longest_read_streak_before_edit"], 3)
        self.assertEqual(data["repeat_read_calls_before_edit"], 1)
        self.assertEqual(data["repeat_read_calls"], 1)
        self.assertEqual(data["overlapping_read_calls_observed"], 2)
        self.assertEqual(data["overlapping_lines_observed"], 6)
        self.assertEqual(data["tool_output_tokens"], 18)
        self.assertEqual(data["elapsed_ms"], 16)

    def test_noop_edit_not_first_edit_and_missing_spans_are_explicit(self):
        trace = [metadata(), call(1, "a", "search_text"),
                 result(2, "a"), call(3, "b", "patch", "edit"),
                 result(4, "b", changes=[{"path": "src/lib.rs", "before": SHA, "after": SHA}]),
                 call(5, "c", "patch", "edit"), result(6, "c", changes=[change()], ok=False),
                 end(8, False)]
        data = bench.summarize(trace)["metrics"]
        self.assertEqual(data["time_to_first_edit_ms"], 6)
        self.assertEqual(data["calls_before_first_edit"], 2)
        self.assertEqual(data["read_results_without_spans"], 1)

    def test_no_first_edit_is_not_zero(self):
        trace = [metadata(), call(1, "q", "search_text"), result(2, "q"), end(5, False)]
        data = bench.summarize(trace)["metrics"]
        self.assertIsNone(data["time_to_first_edit_ms"])
        self.assertEqual(data["calls_before_first_edit"], 1)

    def test_measured_token_counts(self):
        trace = [metadata(token_method="measured:test"), call(1, "q", "read_lines"),
                 dict(result(2, "q"), output_tokens=7), end(3)]
        self.assertEqual(bench.summarize(trace)["metrics"]["tool_output_tokens"], 7)

    def test_parallel_call_starts_count_until_first_observed_edit(self):
        trace = [metadata(), call(1, "q", "read_lines"), call(2, "e", "patch", "edit"),
                 result(3, "q", spans=[]), result(4, "e", changes=[change()]), end(5)]
        self.assertEqual(bench.summarize(trace)["metrics"]["calls_before_first_edit"], 1)

    def test_invalid_lifecycle_or_evidence_fails_closed(self):
        trace = [metadata(), call(1, "q", "read_lines"), result(2, "q"), end(3)]
        for malformed in (
            [trace[0], trace[1], trace[-1]], # missing result
            [trace[0], trace[2], trace[-1]], # unknown id
            [trace[0], trace[1], dict(trace[2], t_ms=0), trace[-1]], # time reversal
            [trace[0], trace[1], dict(trace[2], changes=[{"path": "../outside", "before": SHA, "after": SHA}]), trace[-1]],
            [trace[0], trace[1], dict(trace[2], read_spans=[span(0, 1)]), trace[-1]],
        ):
            with self.subTest(malformed=malformed):
                with self.assertRaises(ValueError):
                    bench.summarize(malformed)
        contradictory = copy.deepcopy(trace)
        contradictory[-1]["acceptance"]["test_exit_code"] = 9
        with self.assertRaises(ValueError):
            bench.summarize(contradictory)

    def test_compare_requires_matched_trials_and_correctness(self):
        baseline = bench.summarize([metadata(), call(1, "q", "read"), result(2, "q"),
                                  call(4, "e", "edit", "edit"), result(8, "e", changes=[change()]), end(10)])
        candidate = bench.summarize([metadata("candidate"), call(1, "e", "edit", "edit"),
                                    result(4, "e", changes=[change()]), end(5)])
        report = bench.compare([baseline, candidate])
        self.assertEqual(report["comparable_speed_pairs"], 1)
        self.assertEqual(report["paired_median_candidate_minus_baseline"]["time_to_first_edit_ms"], -4)
        failed = copy.deepcopy(candidate)
        failed["acceptance"] = end(5, False)["acceptance"]
        report = bench.compare([baseline, failed])
        self.assertEqual(report["both_pass_pairs"], 0)
        self.assertEqual(report["paired_median_candidate_minus_baseline"], {})
        mismatch = copy.deepcopy(candidate)
        mismatch["meta"]["model"] = "different"
        for entries in ([baseline], [baseline, mismatch], [baseline, baseline]):
            with self.assertRaises(ValueError):
                bench.compare(entries)


if __name__ == "__main__":
    unittest.main()
