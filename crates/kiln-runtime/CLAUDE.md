# `kiln-runtime`

The `kiln-runtime` command and the daemon: the loops, their stations and gates. `src/` has one folder per feature; `main.rs` (the command line) is the only file beside them.
New code goes in the folder of the feature that owns it.

| Folder | Holds |
| --- | --- |
| `intake/` | the intake loop: queue, triage station, pass |
| `implement/` | the implement loop: pass, stations on the host, import of their commits, evidence, the issue's workspace |
| `ideate/` | the ideate loop: the station that proposes new issues, and the pass that files them in `Proposed` |
| `merge/` | the merge loop: preparing pull requests, batching and merging them, SonarCloud |
| `deploy/` | the deploy loop: what a merge needs deployed, the live site, cleanup |
| `loops/` | the loops as plain functions, called by the commands and the daemon |
| `daemon/` | the long-running process: queue, scheduler, webhooks, shutdown |
| `shadow/` | the shadow pass and its status table |
| `gates/` | the factory's gates as commands, and the sandbox branch code runs in |
| `sandbox/` | the model stations' sandbox: runner, provisioning, scan, self-check |
| `proxy/` | the credential proxy (`kiln-runtime proxy`): registry tunnel, provider forwarder, admin API and its client |
| `git/` | git and GitHub |
| `linear/` | Linear and its projects |
| `store/` | Kiln's SQLite database |
| `config/` | Kiln's and the factory's configuration |
| `shared/` | what several features use: commands, locks, read-only sources, background steps, test fixtures |

Folders use each other freely, cycles included: no guard holds a layering.

A few tests start the test binary again to run one test in its own process, naming it by module path (`sandbox::tests::…`,
`daemon::shutdown::tests::…`, and others): moving such a module means changing that string. They fail if it is wrong.
