# Overview: three cards

## Intent
The Overview shows three cards and no other content sections: Recently Completed, Needs Attention, Running.

## Page
In this order, under the "Overview" heading:

| Card | Rows | When empty |
|---|---|---|
| Recently Completed | issues that reached Done in the past 7 days, newest first: key, title, project, completion time | "Nothing completed in the last 7 days." |
| Needs Attention | today's "Waiting for you" rows, then today's "Check" rows, an open merge stop first (added after review: only the removed Limits row showed it) | "Nothing needs your attention." |
| Running | today's "Running now" list, unchanged | unchanged |

The "last recorded" line, stale and failed-poll warnings, the unlisted-projects note and the no-projects
message stay: they say when or why the page is incomplete.

Removed from the page: the Projects cards, Limits and "No action".

## Approaches
1. **Derive completion from the decisions Kiln already stores (picked).** Changes the GUI server, API and page
   only. The time is when Kiln first saw the issue as Done, so it is as precise as the pass interval.
2. **Store Linear's `completedAt`.** Exact, but changes the runtime's Linear query and the store's schema.
3. **Derive from `deploy_actions`.** Misses issues that reach Done without a deploy action.

## Behaviour
- An issue is completed when its newest decision is `Closed`. Its completion time is the first `Closed` decision
  after its last decision that was not `Closed`, so later passes do not move it and a reopened issue starts again.
- Only configured projects are listed, as elsewhere. Canceled and duplicate issues are not read by the runtime
  as closed, so they do not appear.
- An issue never recorded as anything but `Closed` is left out, as its completion time is unknown. (Changed after
  review: the approved text listed such issues at the pass's time, which also showed an old Done issue as completed
  today when someone edited it.)

## Changes
- `kiln-api`: `Overview` gains `completed` (key, project, title, time), empty when absent from older JSON.
- `kiln-gui-server`: a reader query for completion times; `/api/overview` filters to 7 days and sorts.
- `kiln-gui`: view-model and view for the three cards; delete GUI code left unused.
- `docs/coordinator.md`: describe the new Overview.

The API fields the page no longer draws (`limits`, `no_action`, most of `projects`) stay: trimming the response is not
part of this change. The Pipeline page reads the same endpoint but only the project names.

Tests come first in each crate.
