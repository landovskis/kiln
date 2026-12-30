"""What a `bazel test` run did, read from its build event file (`--build_event_json_file`) and its test logs.

`read_events` gives each expected test target a status, from the events alone: `passed`, `failed`, `not_built` or
`skipped`. `listed` and `results` read the names of a target's tests from its log. Test ids are `<label>::<name>`.

The branch under test is untrusted and its tests can print into their own logs, so a log never changes a status, and that
of a passed target is refused when it does not agree with libtest's own counts. A test that sets out to forge the whole of
a log, counts and all, is not told apart. Whatever else is not understood raises ValueError, save in the log of a target
that already failed: that one fails as itself. Read the logs before the next Bazel run: it writes over them.

Standard library only; test_bazel_results.py tests it, over output recorded from Bazel.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import unquote, urlsplit

# The name of the result a failed target gets when its log does not say which test failed (a timeout, an abort).
ITSELF = "(the target itself)"

# Bazel's test statuses. FLAKY passed only on a retry, which is not a pass here. The last group is no result at all
# (NO_STATUS is the default, which the JSON may leave out).
_PASSED = "PASSED"
_FAILED = {"FAILED", "TIMEOUT", "FLAKY"}
_NO_RESULT = {"NO_STATUS", "INCOMPLETE", "REMOTE_FAILURE", "FAILED_TO_BUILD", "TOOL_HALTED_BEFORE_TESTING"}

# Counts are bounded: int() itself refuses a few thousand digits, which a test can print.
_RUNNING = re.compile(r"running (\d{1,9}) tests?")
_RESULT = re.compile(r"test (.+?) \.\.\. (ok|FAILED|ignored(?:, .*)?)")
_SUMMARY = re.compile(r"test result: (ok|FAILED)\. (\d{1,9}) passed; (\d{1,9}) failed; (\d{1,9}) ignored; (\d{1,9}) measured;.*")
_LISTED = re.compile(r"(.+): (test|benchmark)")
_LIST_TOTAL = re.compile(r"(\d+) tests?, (\d+) benchmarks?")
_WORSE = {"ok": 0, "ignored": 1, "failed": 2}


@dataclass(frozen=True)
class Target:
    label: str
    status: str  # passed, failed, not_built or skipped
    log: Path | None
    timed_out: bool = False  # failed because Bazel killed a test at its time limit
    flaky: bool = False  # failed, and passed on a retry: a result that is no clean pass or fail


@dataclass
class _Seen:
    """What the events say of one label."""

    built: bool = False
    not_built: bool = False
    skipped: bool = False
    result: dict | None = None
    summary: dict | None = None


# ---- events ---------------------------------------------------------------------------------------------------------


def _object(value: object, what: str) -> dict:
    if not isinstance(value, dict):
        raise ValueError(f"the build events: {what} is not an object")
    return value


def _collect(events: Path) -> dict[str, _Seen]:
    seen: dict[str, _Seen] = {}
    finished = False
    try:
        text = events.read_bytes().decode("utf-8")
    except OSError as error:
        raise ValueError(f"cannot read the build events {events}: {error}") from error
    for line in text.split("\n"):
        if not line.strip():
            continue
        event = _object(json.loads(line), "a line")
        ident = _object(event.get("id"), "an event's id")
        if "buildFinished" in ident:
            finished = "finished" in event
            continue
        for kind in ("targetCompleted", "testResult", "testSummary"):
            if kind not in ident:
                continue
            label = _object(ident[kind], kind).get("label")
            if not isinstance(label, str):
                raise ValueError(f"the build events: a {kind} has no label")
            _note(seen.setdefault(label, _Seen()), kind, label, event)
    if not finished:
        raise ValueError("the build events do not end with buildFinished: the file is cut short")
    return seen


def _note(of: _Seen, kind: str, label: str, event: dict) -> None:
    if "aborted" in event:
        if _object(event["aborted"], "aborted").get("reason") == "SKIPPED":
            of.skipped = True
        else:
            of.not_built = True
    elif kind == "targetCompleted":
        if _object(event.get("completed"), "completed").get("success") is True:
            of.built = True
        else:
            of.not_built = True
    else:
        payload = _object(event.get(kind), kind)
        if (of.result if kind == "testResult" else of.summary) is not None:
            # Shards, attempts, runs or two configurations: none was recorded, and one Target holds one log.
            raise ValueError(f"{label}: more than one {kind}; sharded, retried and repeated tests are not read")
        cached = payload.get("cachedLocally") or payload.get("totalNumCached")
        if cached or _object(payload.get("executionInfo", {}), "executionInfo").get("cachedRemotely"):
            raise ValueError(f"{label}: a cached test result; run with --nocache_test_results")
        if kind == "testResult":
            of.result = payload
        else:
            of.summary = payload


def _status(label: str, seen: _Seen) -> str:
    if seen.skipped:
        if seen.summary is not None or seen.result is not None:
            raise ValueError(f"{label}: both skipped and tested")
        return "skipped"
    if seen.summary is None or seen.not_built or not seen.built:
        return "not_built"
    overall = seen.summary.get("overallStatus", "NO_STATUS")
    if not isinstance(overall, str):
        raise ValueError(f"{label}: unknown test status {overall!r}")
    if overall in _NO_RESULT:
        return "not_built"
    if overall in _FAILED:
        return "failed"
    if overall != _PASSED:
        raise ValueError(f"{label}: unknown test status {overall!r}")
    if seen.result is None:
        raise ValueError(f"{label}: passed, with no testResult and so no log")
    return "passed" if seen.result.get("status") == _PASSED else "failed"


def _log(result: dict | None) -> Path | None:
    outputs = (result or {}).get("testActionOutput", [])
    if not isinstance(outputs, list):
        raise ValueError("the build events: testActionOutput is not a list, so no log is named")
    for output in outputs:
        if _object(output, "a test output").get("name") == "test.log":
            address = output.get("uri", "")
            if not isinstance(address, str):
                raise ValueError("the build events: the test log's uri is not a string")
            uri = urlsplit(address)
            if uri.scheme == "file" and not uri.netloc:
                return Path(unquote(uri.path))
    return None


def read_events(events: Path, expected: set[str]) -> dict[str, Target]:
    """Each of the `expected` test labels (those `bazel query 'tests(...)'` names) as the run left it."""
    if not expected:
        raise ValueError("no test target is expected: a run of nothing proves nothing")
    seen = _collect(events)
    unexpected = sorted(label for label, of in seen.items() if label not in expected and (of.summary or of.result))
    if unexpected:
        raise ValueError(f"test results of targets that were not expected: {', '.join(unexpected)}")
    targets = {}
    for label in sorted(expected):
        of = seen.get(label, _Seen())
        status = _status(label, of)
        log = _log(of.result) if status in ("passed", "failed") else None
        if status == "passed" and (log is None or not log.is_file()):
            raise ValueError(f"{label}: passed, with no readable log")
        timed_out = status == "failed" and (of.summary or {}).get("overallStatus") == "TIMEOUT"
        flaky = status == "failed" and (of.summary or {}).get("overallStatus") == "FLAKY"
        targets[label] = Target(label, status, log, timed_out, flaky)
    return targets


# ---- logs -----------------------------------------------------------------------------------------------------------


def _lines(log: Path) -> list[str]:
    # Split at \n alone: a test can print any other line break, and must not start a line with one.
    try:
        return log.read_bytes().decode("utf-8", errors="replace").split("\n")
    except OSError as error:
        raise ValueError(f"cannot read the test log {log}: {error}") from error


def listed(target: Target) -> set[str]:
    """The tests a `--test_arg=--list` run of a passed target names."""
    if target.status != "passed":
        raise ValueError(f"{target.label}: {target.status}, so it lists no tests")
    assert target.log is not None  # read_events gives a passed target its log
    lines = _lines(target.log)
    names = [found.group(1) for line in lines if (found := _LISTED.fullmatch(line))]
    totals = [int(found.group(1)) + int(found.group(2)) for line in lines if (found := _LIST_TOTAL.fullmatch(line))]
    # A target that is no libtest binary (those of //bazel:all) logs no listing at all.
    if not totals and not names and not any(_RUNNING.fullmatch(line) for line in lines):
        return set()
    if totals != [len(names)] or len(set(names)) != len(names):
        raise ValueError(f"{target.label}: the log is not a whole listing ({len(names)} names, totals {totals})")
    return {f"{target.label}::{name}" for name in names}


def _run(target: Target) -> tuple[dict[str, str], bool]:
    """A run log's results by name, and whether it is a whole libtest report (or that of no libtest binary). Only the log of
    a passed target is refused."""
    if target.log is None:
        return {}, False
    try:
        lines = _lines(target.log)
    except ValueError:
        if target.status == "failed":
            return {}, False
        raise
    summaries = [(at, found) for at, line in enumerate(lines) if (found := _SUMMARY.fullmatch(line))]
    # libtest prints every result before `failures:`; what follows is what the failed tests printed.
    end = lines.index("failures:") if "failures:" in lines else len(lines)
    found_results = [found for line in lines[:end] if (found := _RESULT.fullmatch(line))]
    results: dict[str, str] = {}
    for found in found_results:
        name = found.group(1).removesuffix(" - should panic")
        outcome = {"ok": "ok", "FAILED": "failed"}.get(found.group(2), "ignored")
        if name not in results or _WORSE[outcome] > _WORSE[results[name]]:
            results[name] = outcome
    if not summaries:
        started = found_results or any(_RUNNING.fullmatch(line) for line in lines)
        if started and target.status == "passed":
            raise ValueError(f"{target.label}: passed, but its tests did not report to the end (did one exit?)")
        return results, not started
    at, summary = summaries[-1]  # the last: what a failed test printed may look like one
    verdict, passed, failed, ignored, measured = summary.group(1), *map(int, summary.group(2, 3, 4, 5))
    ran = passed + failed + ignored  # a benchmark's line is no result here
    running = next((int(found.group(1)) for line in lines if (found := _RUNNING.fullmatch(line))), None)
    agrees = len(found_results) == ran and running == ran + measured
    if target.status == "passed" and (not agrees or verdict != "ok" or failed):
        raise ValueError(f"{target.label}: the log's lines and counts do not agree with its summary, line {at + 1}")
    return results, agrees


def results(target: Target) -> dict[str, str]:
    """Each test a run of the target reports, with `ok`, `failed` or `ignored`. A failed target whose log does not show
    which test failed gets `(the target itself)`, failed."""
    if target.status not in ("passed", "failed"):
        raise ValueError(f"{target.label}: {target.status}, so it has no results")
    found, whole = _run(target)
    if target.status == "failed" and (not whole or "failed" not in found.values()):
        found[ITSELF] = "failed"
    return {f"{target.label}::{name}": outcome for name, outcome in found.items()}
