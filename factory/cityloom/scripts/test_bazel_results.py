"""Tests of bazel_results.py, over Bazel's own recorded events (testdata/bep/, see the spike's step 5)."""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Callable

import pytest

import bazel_results
from bazel_results import Target, listed, read_events, results

BEP = Path(__file__).resolve().parent / "testdata" / "bep"
UNIT = "//crates/transit/cityloom_transitmodel:unit"
WINDOWS = "//crates/transit/cityloom_transitmodel:windows_only"
STREETS = "//crates/streets/cityloom_streetsmodel:unit"
ITSELF = f"{UNIT}::(the target itself)"
PERIODS = {
    f"{UNIT}::schedule::tests::period_windows_and_day_kinds",
    f"{UNIT}::schedule::tests::periods_have_names_and_hourly_rates",
    f"{UNIT}::tests::retention_is_24_calendar_months",
}


def record(tmp_path: Path, case: str, edit: Callable[[list], list] | None = None, log: str | None = None) -> Path:
    """A copy of a recorded case whose log URIs name a file of `tmp_path`, holding `log` or the recorded one."""
    copy = tmp_path / f"{case}.log"
    recorded = BEP / f"{case}.unit.test.log"
    if log is not None:
        copy.write_text(log, encoding="utf-8")
    elif recorded.exists():
        copy.write_bytes(recorded.read_bytes())
    text = re.sub(r"file:///home/kiln/ob/[^\"]*/test\.log", copy.as_uri(), (BEP / f"{case}.json").read_text(encoding="utf-8"))
    events = [json.loads(line) for line in text.splitlines()]
    path = tmp_path / f"{case}.json"
    path.write_text("".join(json.dumps(event) + "\n" for event in (edit(events) if edit else events)), encoding="utf-8")
    return path


def unit(tmp_path: Path, case: str, **changes) -> Target:
    return read_events(record(tmp_path, case, **changes), {UNIT})[UNIT]


def of(events: list, kind: str) -> list:
    return [event for event in events if kind in event["id"]]


def without(kind: str) -> Callable[[list], list]:
    return lambda events: [event for event in events if kind not in event["id"]]


def changed(kind: str, **fields) -> Callable[[list], list]:
    def edit(events: list) -> list:
        for event in of(events, kind):
            event[kind].update(fields)
        return events

    return edit


def test_a_passing_target_names_its_tests(tmp_path: Path) -> None:
    target = unit(tmp_path, "pass")
    assert (target.label, target.status) == (UNIT, "passed")
    assert results(target) == {name: "ok" for name in PERIODS}


def test_a_failing_target_names_the_failed_test(tmp_path: Path) -> None:
    target = unit(tmp_path, "fail")
    assert target.status == "failed"
    expected = {name: "ok" for name in PERIODS | {f"{UNIT}::spike_fail::this_one_passes"}}
    expected[f"{UNIT}::spike_fail::this_one_fails"] = "failed"
    assert results(target) == expected


@pytest.mark.parametrize("case", ["timeout", "abort"])
def test_a_target_that_fails_without_naming_a_test_fails_as_itself(tmp_path: Path, case: str) -> None:
    target = unit(tmp_path, case)
    assert target.status == "failed"
    got = results(target)
    assert got[ITSELF] == "failed"
    assert set(got.values()) - {"ok", "failed"} == set()
    assert [name for name, outcome in got.items() if outcome == "failed"] == [ITSELF]


def test_a_failed_target_stays_failed_whatever_its_log_says(tmp_path: Path) -> None:
    log = (BEP / "pass.unit.test.log").read_text(encoding="utf-8")
    target = unit(tmp_path, "fail", log=log)
    assert target.status == "failed"
    assert results(target)[ITSELF] == "failed"


def test_a_build_error_is_not_built(tmp_path: Path) -> None:
    assert unit(tmp_path, "build-error") == Target(UNIT, "not_built", None)


def test_an_incompatible_target_is_skipped_and_a_skipped_library_is_not_reported(tmp_path: Path) -> None:
    targets = read_events(record(tmp_path, "skipped"), {UNIT, WINDOWS})
    assert {label: target.status for label, target in targets.items()} == {UNIT: "passed", WINDOWS: "skipped"}


def test_a_test_target_the_events_give_no_result_for_is_not_built(tmp_path: Path) -> None:
    assert unit(tmp_path, "pass", edit=without("testSummary")).status == "not_built"
    assert unit(tmp_path, "pass", edit=lambda events: of(events, "targetConfigured") + of(events, "buildFinished")).status == "not_built"


def test_an_expected_target_missing_from_the_events_is_not_built(tmp_path: Path) -> None:
    assert read_events(record(tmp_path, "pass"), {UNIT, STREETS})[STREETS] == Target(STREETS, "not_built", None)


def test_a_target_that_failed_analysis_is_not_built(tmp_path: Path) -> None:
    targets = read_events(record(tmp_path, "analysis-failure"), {UNIT, STREETS})
    assert (targets[UNIT].status, targets[STREETS].status) == ("not_built", "passed")


@pytest.mark.parametrize("case", ["should-panic", "should-panic-list"])
def test_a_should_panic_test_has_one_name_in_a_run_and_a_listing(tmp_path: Path, case: str) -> None:
    target = unit(tmp_path, case)
    names = listed(target) if case.endswith("list") else set(results(target))
    assert names == PERIODS | {f"{UNIT}::spike_panic::this_one_must_panic"}


def test_ignored_tests_with_and_without_a_reason(tmp_path: Path) -> None:
    got = results(unit(tmp_path, "ignored"))
    assert got[f"{UNIT}::spike_ignored::ignored_with_a_reason"] == "ignored"
    assert got[f"{UNIT}::spike_ignored::ignored_without_a_reason"] == "ignored"
    assert sorted(got.values()) == ["ignored", "ignored", "ok", "ok", "ok"]


def test_listings(tmp_path: Path) -> None:
    assert listed(unit(tmp_path, "list")) == PERIODS | {f"{UNIT}::spike_ignored::this_one_is_ignored"}
    assert listed(unit(tmp_path, "list-ignored")) == {f"{UNIT}::spike_ignored::this_one_is_ignored"}


def test_a_log_of_only_a_header_names_nothing(tmp_path: Path) -> None:
    header = f'exec ${{PAGER:-/usr/bin/less}} "$0" || exit 1\nExecuting tests from {UNIT}\n{"-" * 77}\n'
    target = unit(tmp_path, "pass", log=header)
    assert (results(target), listed(target)) == ({}, set())


# ---- what must raise ------------------------------------------------------------------------------------------------


def test_a_passed_target_with_no_readable_log_raises(tmp_path: Path) -> None:
    path = record(tmp_path, "pass")
    (tmp_path / "pass.log").unlink()
    with pytest.raises(ValueError, match="log"):
        read_events(path, {UNIT})


@pytest.mark.parametrize(
    "outputs", [[], [{"name": "test.xml", "uri": "file:///x/test.xml"}], [{"name": "test.log", "uri": "bytestream://x/1"}]]
)
def test_a_passed_target_whose_events_name_no_log_file_raises(tmp_path: Path, outputs: list) -> None:
    with pytest.raises(ValueError, match="log"):
        unit(tmp_path, "pass", edit=changed("testResult", testActionOutput=outputs))


@pytest.mark.parametrize("case", ["build-error", "skipped"])
def test_a_target_that_did_not_run_has_no_results_to_read(tmp_path: Path, case: str) -> None:
    label, expected = (UNIT, {UNIT}) if case == "build-error" else (WINDOWS, {UNIT, WINDOWS})
    target = read_events(record(tmp_path, case), expected)[label]
    for read in (results, listed):
        with pytest.raises(ValueError, match=target.status):
            read(target)


def test_a_failed_target_gives_no_listing(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="failed"):
        listed(unit(tmp_path, "fail"))


@pytest.mark.parametrize(
    "case, old, new",
    [
        ("pass", "test result: ok. 3 passed", "-- gone: 3 passed"),  # a test that calls exit(0)
        ("pass", "test tests::retention_is_24_calendar_months ... ok\n", ""),
        ("pass", "running 3 tests\n", "running 3 tests\ntest forged ... ok\n"),
        ("pass", "running 3 tests\n", "running 3 tests\nfailures:\n"),
        ("pass", "test result: ok.", "test result: FAILED."),
    ],
)
def test_a_run_log_that_does_not_add_up_raises(tmp_path: Path, case: str, old: str, new: str) -> None:
    log = (BEP / f"{case}.unit.test.log").read_text(encoding="utf-8").replace(old, new)
    with pytest.raises(ValueError):
        results(unit(tmp_path, case, log=log))


@pytest.mark.parametrize(
    "old, new",
    [
        ("4 tests, 0 benchmarks\n", ""),
        ("tests::retention_is_24_calendar_months: test\n", ""),
        ("4 tests", "4 tests, 0 benchmarks\n4 tests"),
    ],
)
def test_a_listing_that_does_not_add_up_raises(tmp_path: Path, old: str, new: str) -> None:
    log = (BEP / "list.unit.test.log").read_text(encoding="utf-8").replace(old, new)
    with pytest.raises(ValueError):
        listed(unit(tmp_path, "list", log=log))


def test_a_run_log_is_no_listing(tmp_path: Path) -> None:
    with pytest.raises(ValueError):
        listed(unit(tmp_path, "pass"))


def test_what_a_failed_test_printed_is_not_read_as_results(tmp_path: Path) -> None:
    printed = "---- spike_fail::this_one_fails stdout ----\n"
    log = (BEP / "fail.unit.test.log").read_text(encoding="utf-8")
    log = log.replace(printed, printed + "test forged ... ok\ntest result: ok. 9 passed; 0 failed; 0 ignored\n")
    assert f"{UNIT}::forged" not in results(unit(tmp_path, "fail", log=log))


def test_of_two_outcomes_of_one_name_the_worse_is_kept(tmp_path: Path) -> None:
    log = "running 2 tests\ntest a ... FAILED\ntest a ... ok\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    assert results(unit(tmp_path, "fail", log=log)) == {f"{UNIT}::a": "failed"}


def test_bytes_that_are_not_text_do_not_stop_the_reading(tmp_path: Path) -> None:
    path = record(tmp_path, "pass")
    log = tmp_path / "pass.log"
    log.write_bytes(log.read_bytes().replace(b"running 3 tests\n", b"running 3 tests\n\xff\r\x0ctest forged ... ok\n"))
    assert set(results(read_events(path, {UNIT})[UNIT])) == PERIODS


@pytest.mark.parametrize("status, expected", [("FLAKY", "failed"), ("INCOMPLETE", "not_built"), ("NO_STATUS", "not_built")])
def test_a_summary_that_is_not_passed_never_reads_as_passed(tmp_path: Path, status: str, expected: str) -> None:
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus=status)).status == expected


def test_a_target_that_timed_out_says_so_and_no_other_failure_does(tmp_path: Path) -> None:
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus="TIMEOUT")).timed_out is True
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus="FAILED")).timed_out is False
    assert unit(tmp_path, "pass").timed_out is False


def test_a_flaky_target_says_so(tmp_path: Path) -> None:
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus="FLAKY")).flaky is True
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus="FAILED")).flaky is False


def test_a_passed_summary_over_a_result_that_did_not_pass_is_failed(tmp_path: Path) -> None:
    assert unit(tmp_path, "pass", edit=changed("testResult", status="FAILED")).status == "failed"


def test_a_passed_summary_of_a_target_that_was_not_built_is_not_built(tmp_path: Path) -> None:
    assert unit(tmp_path, "pass", edit=without("targetCompleted")).status == "not_built"


@pytest.mark.parametrize(
    "edit",
    [
        changed("testSummary", overallStatus="SPLENDID"),
        lambda events: events + of(events, "testResult"),  # shards, attempts or runs
        lambda events: events + of(events, "testSummary"),
        changed("testResult", cachedLocally=True),
        changed("testResult", executionInfo={"cachedRemotely": True}),
        changed("testSummary", totalNumCached=1),
        without("testResult"),
        without("buildFinished"),
        lambda events: events + [{"nothing": 1}],
        lambda events: events + [["a list"]],
    ],
    ids=["status", "results", "summaries", "cached", "cached-remotely", "cached-summary", "no-result", "cut", "no-id", "no-object"],
)
def test_events_that_are_not_understood_raise(tmp_path: Path, edit: Callable[[list], list]) -> None:
    with pytest.raises(ValueError):
        unit(tmp_path, "pass", edit=edit)


def test_a_line_that_is_not_json_raises(tmp_path: Path) -> None:
    path = record(tmp_path, "pass")
    path.write_text(path.read_text(encoding="utf-8") + "{", encoding="utf-8")
    with pytest.raises(ValueError):
        read_events(path, {UNIT})


def test_a_result_of_a_target_that_was_not_expected_raises(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="expected"):
        read_events(record(tmp_path, "pass"), {STREETS})


def test_expecting_no_test_raises(tmp_path: Path) -> None:
    with pytest.raises(ValueError):
        bazel_results.read_events(record(tmp_path, "pass"), set())


def completed_as(**payload) -> Callable[[list], list]:
    """The targetCompleted events with `payload` in place of what they said."""

    def edit(events: list) -> list:
        return [{"id": event["id"], **payload} if "targetCompleted" in event["id"] else event for event in events]

    return edit


@pytest.mark.parametrize(
    "edit",
    [
        changed("testResult", testActionOutput=None),
        changed("testResult", testActionOutput=3),
        changed("testResult", testActionOutput=["test.log"]),
        changed("testResult", testActionOutput=[{"name": "test.log", "uri": 3}]),
        changed("testResult", executionInfo=[]),
        changed("testSummary", overallStatus=["PASSED"]),
        changed("testSummary", overallStatus={}),
        completed_as(completed=None),
        completed_as(aborted="SKIPPED"),
        completed_as(aborted={"reason": "SKIPPED"}),  # skipped, yet tested
        lambda events: events + [{"id": {"testSummary": {}}}],
        lambda events: without("buildFinished")(events) + [{"id": {"buildFinished": {}}, "aborted": {}}],
    ],
    ids=["outputs-null", "outputs-number", "output-string", "uri", "info", "status-list", "status-object", "completed", "aborted"]
    + ["skipped-and-tested", "no-label", "build-aborted"],
)
def test_fields_of_the_wrong_shape_raise(tmp_path: Path, edit: Callable[[list], list]) -> None:
    with pytest.raises(ValueError):
        unit(tmp_path, "pass", edit=edit)


@pytest.mark.parametrize("status", ["FAILED_TO_BUILD", "REMOTE_FAILURE", "TOOL_HALTED_BEFORE_TESTING"])
def test_every_status_that_is_no_result_is_not_built(tmp_path: Path, status: str) -> None:
    assert unit(tmp_path, "pass", edit=changed("testSummary", overallStatus=status)).status == "not_built"


def test_a_failed_target_with_no_log_fails_as_itself(tmp_path: Path) -> None:
    target = unit(tmp_path, "fail", edit=changed("testResult", testActionOutput=[]))
    assert (target.log, results(target)) == (None, {ITSELF: "failed"})


def test_a_failed_target_whose_named_log_is_missing_fails_as_itself(tmp_path: Path) -> None:
    target = unit(tmp_path, "fail")
    (tmp_path / "fail.log").unlink()
    assert results(target) == {ITSELF: "failed"}


def test_a_log_path_with_escaped_characters_is_read_and_one_on_a_host_is_not(tmp_path: Path) -> None:
    folder = tmp_path / "a folder"
    folder.mkdir()
    assert set(results(unit(folder, "pass"))) == PERIODS
    remote = [{"name": "test.log", "uri": "file://elsewhere/test.log"}]
    with pytest.raises(ValueError, match="log"):
        unit(tmp_path, "pass", edit=changed("testResult", testActionOutput=remote))


def test_a_listing_counts_its_benchmarks(tmp_path: Path) -> None:
    target = unit(tmp_path, "list", log="a: test\nb: benchmark\n1 test, 1 benchmark\n")
    assert listed(target) == {f"{UNIT}::a", f"{UNIT}::b"}


def test_a_listing_that_started_a_run_and_has_no_total_raises(tmp_path: Path) -> None:
    with pytest.raises(ValueError):
        listed(unit(tmp_path, "list", log="running 0 tests\n"))


def test_a_passed_target_whose_summary_counts_a_failure_raises(tmp_path: Path) -> None:
    log = "running 1 test\ntest a ... FAILED\ntest result: ok. 0 passed; 1 failed; 0 ignored; 0 measured;\n"
    with pytest.raises(ValueError):
        results(unit(tmp_path, "pass", log=log))


@pytest.mark.parametrize("content", [None, b"", b"\xff\n"], ids=["missing", "empty", "not-text"])
def test_an_events_file_that_cannot_be_read_raises_valueerror(tmp_path: Path, content: bytes | None) -> None:
    path = tmp_path / "events.json"
    if content is not None:
        path.write_bytes(content)
    with pytest.raises(ValueError):
        read_events(path, {UNIT})


def test_a_listing_that_repeats_a_name_raises(tmp_path: Path) -> None:
    with pytest.raises(ValueError):
        listed(unit(tmp_path, "list", log="a: test\na: test\n2 tests, 0 benchmarks\n"))


def test_a_log_with_two_reports_raises(tmp_path: Path) -> None:
    log = (BEP / "pass.unit.test.log").read_text(encoding="utf-8")
    with pytest.raises(ValueError):
        results(unit(tmp_path, "pass", log=log + log))


def test_a_failed_summary_with_no_result_fails_as_itself(tmp_path: Path) -> None:
    def edit(events: list) -> list:
        return changed("testSummary", overallStatus="FAILED")(without("testResult")(events))

    target = unit(tmp_path, "pass", edit=edit)
    assert (target.status, target.log, results(target)) == ("failed", None, {ITSELF: "failed"})


SUMMARY = "test result: ok. {} passed; {} failed; 0 ignored; {} measured; 0 filtered out; finished in 0.00s\n"


@pytest.mark.parametrize(
    "log",
    [
        "running 50 tests\n" + SUMMARY.format(0, 0, 0),
        "running 2 tests\ntest a ... ok\n" + SUMMARY.format(1, 0, 0),
        "test a ... ok\n" + SUMMARY.format(1, 0, 0),  # no `running` line
        "running 0 tests\nrunning 1 test\ntest a ... ok\n" + SUMMARY.format(1, 0, 0),  # the first counts
    ],
    ids=["none-ran", "one-short", "no-running", "second-running"],
)
def test_a_passed_report_that_ran_other_than_it_started_raises(tmp_path: Path, log: str) -> None:
    with pytest.raises(ValueError):
        results(unit(tmp_path, "pass", log=log))


def test_benchmarks_count_among_the_running(tmp_path: Path) -> None:
    log = "running 2 tests\ntest a ... ok\ntest b ... bench: 1 ns/iter\n" + SUMMARY.format(1, 0, 1)
    assert results(unit(tmp_path, "pass", log=log)) == {f"{UNIT}::a": "ok"}


@pytest.mark.parametrize(
    "log",
    [
        "running 1 test\ntest a ... hello\nFAILED\n" + SUMMARY.format(0, 1, 0),  # output between name and outcome
        "running 1 test\nhellotest a ... FAILED\n" + SUMMARY.format(0, 1, 0),  # a write with no newline
        "running 2 tests\ntest result: ok. 9 passed; 0 failed; 0 ignored; 0 measured;\n",  # printed, then an abort
        "running 1 test\nfailures:\ntest a ... FAILED\n" + SUMMARY.format(0, 1, 0),
        "running 5 tests\ntest a ... FAILED\n" + SUMMARY.format(0, 1, 0),
        "running 2 tests\nfoo: test\n",  # a script's own output
    ],
    ids=["split-line", "prefixed-line", "printed-summary", "bare-failures", "running", "script"],
)
def test_the_log_of_a_failed_target_never_raises(tmp_path: Path, log: str) -> None:
    assert results(unit(tmp_path, "fail", log=log))[ITSELF] == "failed"
