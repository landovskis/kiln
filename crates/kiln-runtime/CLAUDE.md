# `kiln-runtime`

The `kiln-runtime` daemon: the loops, their stations and gates. `src/` has one folder per feature; `main.rs` (the command line, which starts the daemon or runs `notify once` or `metrics`) is the only file beside them.
New code goes in the folder of the feature that owns it.

| Folder | Holds |
| --- | --- |
| `intake/` | the intake and plan loops: queue, station host, pass; their rules (triage's and the plan's checks, the queue's ranking, the record texts) |
| `implement/` | the implement loop: pass, stations on the host, import of their commits, evidence, the issue's workspace; its rules (next step, station answers, acceptance, the import checks, the PR text) |
| `feature/` | the feature loop: its stations (the questions-and-documents station, its review and the breakdown, read-only), their answers and schemas; the pass that copies a request, asks its questions, has the PRD and the specification written and reviewed, breaks an approved specification into tasks and files them, closes the request once they are closed, and hands it back, also after three failed steps in a row (`failures.rs`, counted in the store); its rules (the next step, the round and review counts, the answers and change requests, the approval, the checks of a breakdown) and record texts and station blocks |
| `ideate/` | the ideate loop: the station that proposes new issues, the check of its proposals, and the pass that files them in `Proposed` |
| `explore/` | the exploratory loop: the daily run (a work item in the tracker) and its steps; its rules (when a run is due, the next step, the bug fingerprint, known items, the filing limit), record texts, the browser driver's vocabulary and the session's limits, and the pass with its Linear environment |
| `merge/` | the merge loop: preparing pull requests, batching and merging them, SonarCloud; its rules (the merge plan, the per-PR gates, CI results) |
| `notify/` | telling the person a work item waits for (assign, mention; for a feature request the person who made it) and the reminders; `[notify]` settings; `kiln-runtime notify once` (also run by the plan loop's sweep, and by the feature loop's pass for its own two statuses); the reminder timing rule |
| `metrics/` | `kiln-runtime metrics`: lead time, human wait, change failure and hand-backs per month from the tracker's history, stored in `metrics_months` for the workbench; the figures' rules |
| `deploy/` | the deploy loop: what a merge needs deployed, the live site, cleanup; its rule for whether a deploy went out |
| `loops/` | the loops as plain functions the daemon calls |
| `daemon/` | the long-running process: queue, scheduler, webhooks, shutdown |
| `shadow/` | the shadow pass |
| `gates/` | the factory's gates, and the sandbox branch code runs in |
| `sandbox/` | the model stations' sandbox: runner, provisioning, scan, self-check |
| `proxy/` | the credential proxy (`kiln-runtime proxy`): registry tunnel, provider forwarder, admin API and its client |
| `git/` | git and GitHub |
| `linear/` | Linear and its projects |
| `store/` | Kiln's SQLite database |
| `config/` | Kiln's and the factory's configuration |
| `shared/` | what several features use: commands, locks, read-only sources, background steps, test fixtures |

Folders use each other freely, cycles included: no guard holds a layering.

The rule modules do no I/O. `kiln-core` holds what every loop is built from; a rule that belongs to a loop goes here.

A few tests start the test binary again to run one test in its own process, naming it by module path (`sandbox::tests::…`,
`daemon::shutdown::tests::…`, and others): moving such a module means changing that string. They fail if it is wrong.
