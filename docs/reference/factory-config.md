# The factory folder

`factory_dir` names a folder that belongs to the served repository's factory but lives **outside every checkout**, so that
no branch can change what Kiln reads or runs. It may hold no symbolic links. CityLoom's is carried in
`crates/kiln-runtime/factory/cityloom/`:

| Path | What it holds |
| --- | --- |
| `config.json` | The factory's settings, below. |
| `agents/` | One prompt per station. |
| `scripts/` | The gates (`gate.py`), batching (`batch.py`), the app token (`app_token.py`), the fetch check (`check_fetch.py`) and the app capture (`capture-app.sh`). |

## `config.json`

| Key | Required | Meaning |
| --- | --- | --- |
| `linear.team` | implement | The Linear team. |
| `linear.intake` | yes | The ready state the queue reads first. |
| `linear.fallback` | yes | States read when none is ready; the first is the triage state. Must not hold `intake`. |
| `linear.proposed` | ideate | The state proposals are created in. |
| `linear.states.working`, `review`, `done` | yes | State names. |
| `linear.states.planReview` | no | Turns [plan approval](../guide/delivery-line.md#plan-review) on. |
| `linear.states.handedBack` | no | Turns the [Handed Back](../guide/delivery-line.md#handed-back) status on. |
| `linear.labels.feasible`, `needsReview`, `needsSetup`, `deployFailed`, `blocked` | yes | Label names. |
| `linear.labels.bug` | no | A bug, which `metrics` counts as a failed change. |
| `github.repo` | yes | `owner/name`. |
| `github.base`, `github.evidenceBranch` | implement | The pull requests' target, and where evidence is pushed. |
| `worktrees` | yes | The worktrees folder, relative to the checkout. With `[workspace]` it must be `../worktrees`. |
| `caps.inFlight`, `caps.awaitingApproval` | yes | The most work items building, and pull requests awaiting approval. |
| `rounds.accept` | yes | Product-owner rejection rounds. |
| `rounds.red`, `green`, `review`, `evidence` | implement | Retry rounds of each step. |

A configured state that the Linear team does not have refuses the loop's pass.
