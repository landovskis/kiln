# Capping what a work item spends

```toml
[budget]
max_tokens_per_work_item = 2000000
```

`[budget] max_tokens_per_work_item` (a whole number of 1 or more; no default, so the cap is off while it is absent) holds each
work item to a number of tokens. Unknown keys under `[budget]` are refused, and a `[budget]` that does not load stops every
command that runs a station, rather than letting them run without the cap.

- **What is counted.** The credential proxy adds every token the provider reports for a request (input, cache creation,
  cache reads and output) to the total of the work item the requesting container belongs to: the work item of a station's or
  a gate's sandbox. A container with no work item adds to no total. Ideation has no work item, so it has no cap and its
  tokens go to no total.
- **Per work item, for its lifetime.** The total is never reset by the hour or the day, survives a restart of the proxy, and
  is kept after the idle containers it was counted from are forgotten. It is in the proxy's usage file (`--usage-file`, in
  `[sandbox] state_dir`); a file written before the totals existed still loads, with every work item at 0. Tokens spent
  before the cap was switched on, or before the proxy kept totals, are not counted. A total is kept per work item for good,
  about 25 bytes each, with no pruning. Rolling Kiln back past this change leaves an older proxy that refuses to open a
  usage file holding `work_items` (it refuses unknown keys): delete that key, or the file, before starting it.
- **What happens at the cap.** Before a station's sandbox is made, Kiln asks the proxy how many tokens the work item has
  spent (`GET /work-items/{id}/usage`, which answers `{"tokens": N}` after the same admin token as the other routes, and 0
  for a work item it has not seen). At or above the cap the station is refused with `REFUSED budget: ...`, no sandbox is made
  and the work item is handed back: a `handed back` record whose reason is `budget` (the first line of its text), the
  `needsReview` label and, when configured, the move to Handed Back. This holds for every station that runs for a work item:
  triage, the planner (its plan and the tests flow's replan), the writer, the test-writers, the implementer, the reviewer, the
  evidence check, the walkthrough, the product owner, the merge station and the
  [feature loop](loops/feature.md)'s three (the feature station, its review and the breakdown), whose request is handed back
  with no label. Ideation has no work item. The one-off
  `kiln-runtime triage` command only reports the refusal. Without `[budget]` nothing reads the proxy.
- **When the count cannot be read** (the proxy is down), the station is refused with `REFUSED budget unreadable: ...`: Kiln
  does not start a station it cannot hold to the cap. That does not hand the work item back, for nothing says it is over;
  the pass reports the failure and the next one asks again.
  A proxy of another version than this Kiln is made again when Kiln starts its infrastructure, so it has the route; were one
  without it ever to answer, the route would be a 404 and the refusal this one, naming it.
- **Raising the cap.** Change `max_tokens_per_work_item` in `kiln.toml` and restart the daemon. The value applies to
  every work item, those already over it included, and there is no per-work-item override: raise the cap by what you want
  to give the one that is over. A work item that was handed back stays so until a person takes the `needsReview` label off
  it, or moves it out of `Handed Back` (the plan loop's sweep then removes the label); only then does the next pass start
  its stations again. Removing
  `[budget]` turns the cap off.
