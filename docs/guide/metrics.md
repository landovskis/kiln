# Measuring the line: `kiln-runtime metrics`

```sh
kiln-runtime metrics --config kiln.toml [--root <repository>]
```

Reads the team's work items and each one's state and label history from Linear, prints a table per month and stores the
figures in `metrics_months` (one row per repository and month, replaced on every run) in Kiln's database, where the
workbench's overview card "Delivery" reads them. It reads the tracker only and writes nothing else; it takes no lock and
can be run at any time, also over past work before any switch is turned on, which is how the baseline is found. Exit 0
when it finished, 1 when a read or the store failed, 2 when it was refused (configuration, token) or misused.

- **Lead time**: from the work item's creation to its last move to Done (a reopened work item counts to its last Done), in
  the UTC month it ended in. Cancelled work items are left out. The table gives the median and the 90th percentile.
  A feature work item (one with a trusted `request` record) is not among the requests: its lead time runs from that record to
  its Done, and the table and the card give its median apart.
- **Human wait**: time in `Plan Review`, `In Review` and `Handed Back`, and for a feature request in `Needs answers` and
  `Spec review`, as a share of lead time. Past work, which never had
  `Plan Review` or `Handed Back`, counts the time in `In Review` plus the time a wait label was on. The table's "Built line"
  and "Past work" columns, and the card, say how many of the month's requests each rule measured.
- **Change failure** (a share of deployed batches, as the PRD defines it): a batch is what the merge loop merges together and
  the deploy loop deploys together, and its identity is its merge sha, which each of its work items carries in its trusted
  `merged` record (only a work item's newest merge counts, so a reworked item's old merge is another batch). A batch is
  **deployed** at the earliest trusted `deployed` record of its work items, and **failed** when any of them has a trusted
  `handed back (deploy)` or `deploy-fix` record of that merge, or, once deployed, a valid bug related to one of them
  created from the deploy to 7 days after. A batch belongs to the UTC month it was deployed in; one that failed its deploy
  and was never deployed belongs to the month of its failure. **The denominator is those batches of the month** (deployed
  that month, plus failed and never deployed that month); a batch merged and not yet deployed is in no month. The rate is
  failed over that, a failed batch counts once however many work items carry the record, and a month with no such batch
  shows no rate (`-`; the card says "no deployed batch"). The table and the card show the batches too (`25% (1/4)`). Work
  items with no trusted `merged` record (past work) are in no batch. A valid bug carries the label `linear.labels.bug` of
  the factory's `config.json` and is not Cancelled. The key is optional: without it no work item is a valid bug (the failed
  deploy still counts). Add `"bug": "Bug"` under `linear.labels` to turn it on.
- **Hand-backs**: each trusted `handed back` record is one, in the month it was posted, with the first line of its text as
  the reason; a move into `Handed Back` with no record within 10 minutes is one too, with `no reason recorded`. The deploy
  loop and past work hand back with a label and a record and no move into `Handed Back`, so the records are what counts.
  The comments are read of every work item that is Done (its `completedAt`, or a move to Done) and of those whose
  history ever entered `Handed Back` or ever had a wait label (`deployFailed`, `needsReview`, `needsSetup`, `blocked`)
  added; the latter include a batch whose deploy failed and was never finished, which is not Done. A work item never
  Done and never handed back is not read, and neither is a Cancelled one.
- **Exploratory runs** (the [exploratory loop](loops/explore.md)): a run's work item (the label `linear.labels.exploratoryRun`) is
  no request and in none of the figures above. For each month the table lists, from the run's trusted records, the runs
  that finished in it, the candidates their sessions proposed, those the replays showed twice, and the bugs filed; and, of
  the bugs filed that month, how many were judged **valid** (a person moved the bug out of `Bug review`, and it has not been
  moved back) and how many **rejected** (Cancelled), which is the noise rate. A bug waiting in `Bug review` is neither. Only
  bugs related to a run item are counted.
- **Left out**: a work item that ended in the month but whose history could not be read is counted under "Left out" and
  does not enter any figure; the run exits 1 and names each on stderr.
- **A degraded run keeps what was stored**: if Linear rate limits the run (HTTP 429 or a `RATELIMITED` answer) it stops, and
  if more than 10% of the work items that are not Cancelled could not be read (history or comments, any cause) it stops
  after reading; either way nothing is stored, the figures stored before are kept, and it exits 1 and says so. Up to 10% it
  stores, counts the work items as left out and exits 1. Run it again later.

Unproven until the first live pass: the facts query (`issues` with `completedAt`, `state { type }`, `labels`, `relations` and
`inverseRelations`) against real Linear. Its page sizes (25 issues, 20 labels and 10 relations each way) are chosen to keep
its complexity far under Linear's cap of 10,000; a work item with more labels or relations than that fails the run. Also unproven:
the answer Linear gives a rate-limited key.

The workbench never reaches the tracker, so its card shows what the last run stored; an older database without the table
shows "No figures yet". The run reads the history of every work item that is not Cancelled, one request each: expect it
to take a while on a large team: one request for the history of each work item that is not Cancelled, and one for the
comments (every page) of each that is Done or was handed back, so up to twice as many requests as before the batches.
