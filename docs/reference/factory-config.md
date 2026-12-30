# The factory folder

`factory_dir` names a folder that belongs to the served repository's factory but lives **outside every checkout**, so that
no branch can change what Kiln reads or runs. It may hold no symbolic links. CityLoom's is carried in
`crates/kiln-runtime/factory/cityloom/`:

| Path | What it holds |
| --- | --- |
| `config.json` | The factory's settings, below. |
| `agents/` | Optional: the [station prompts](#station-prompts) this repository replaces. |
| `scripts/` | The gates (`gate.py`), batching (`batch.py`), the app token (`app_token.py`), the fetch check (`check_fetch.py`) and the app capture (`capture-app.sh`), and the exploratory loop's serve, crawl and replay scripts and its browser driver (`explore-*.sh`, `explore-*.cjs`). |

## Station prompts

The prompts, one per station, are shared by all products. `kiln.toml`'s top-level `agents_dir` names their folder;
this repository carries them in `crates/kiln-runtime/factory/agents/`. For each prompt `<name>.md` Kiln reads:

1. `<factory_dir>/agents/<name>.md`, if there is one. It replaces the whole shared prompt.
2. Otherwise `<agents_dir>/<name>.md`.

A replacement that cannot be read is an error: Kiln does not fall back to the shared prompt. Without `agents_dir` only
the factory folder's prompts are read. A product of several repositories replaces a prompt for all of them by pointing
them at one factory folder.

The shared prompts still name CityLoom and its build, so another product replaces them for now.

## `config.json`

| Key | Required | Meaning |
| --- | --- | --- |
| `linear.team` | implement | The Linear team. |
| `linear.intake` | yes | The ready state the queue reads first. |
| `linear.fallback` | yes | States read when none is ready; the first is the triage state. Must not hold `intake`. |
| `linear.proposed` | ideate | The state proposals are created in. |
| `linear.states.working`, `review`, `done` | yes | State names. |
| `linear.states.planReview` | no | Turns [plan approval](../guide/delivery-line.md#plan-review) on. |
| `linear.states.handedBack` | no | Turns the [Handed Back](../guide/delivery-line.md#handed-back) status on; feature needs it. |
| `linear.states.ideating`, `needsAnswers`, `specReview`, `specApproved`, `inDelivery` | feature | The [feature loop](../guide/loops/feature.md)'s five statuses. |
| `linear.labels.feasible`, `needsReview`, `needsSetup`, `deployFailed`, `blocked` | yes | Label names. |
| `linear.states.bugReview` | explore | The status a bug an exploratory run found waits in, for a person to judge. |
| `linear.labels.bug` | no; explore | A bug, which `metrics` counts as a failed change; the [exploratory loop](../guide/loops/explore.md) files its bugs with it. |
| `linear.labels.exploratoryRun` | explore | The label of an exploratory run's work item. |
| `github.repo` | yes | `owner/name`. |
| `github.base`, `github.evidenceBranch` | implement | The pull requests' target, and where evidence is pushed. |
| `worktrees` | yes | The worktrees folder, relative to the checkout. With `[workspace]` it must be `../worktrees`. |
| `caps.inFlight`, `caps.awaitingApproval` | yes | The most work items building, and pull requests awaiting approval. |
| `rounds.accept` | yes | Product-owner rejection rounds. |
| `rounds.red`, `green`, `review`, `evidence` | implement | Retry rounds of each step. |

A configured state that the Linear team does not have refuses the loop's pass; a missing feature status refuses only the
feature loop's.
