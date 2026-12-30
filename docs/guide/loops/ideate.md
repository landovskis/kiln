# Running the ideate loop

The ideate loop's read-only station reads the served repository and the team's issues (every state) and proposes new
work, and Kiln writes the proposals it accepts into Linear's `Proposed` state (`linear.proposed` in the factory's
`config.json`), which no loop reads. A person promotes a proposal by moving it out of `Proposed`, or refuses it by
cancelling it: a cancelled proposal stays in the duplicate check, so the loop does not propose it again.

- Each product is a pass of its own, in the clone of its primary repository, in the product's team. A proposal is
  filed under the Linear project whose topic it fits (the station names the project; an unknown or paused project
  files it with no project, and the pass notes it). Proposals that repeat an existing title (any state, folded for
  case and spacing) or each other are dropped.
- `[ideate]` in `kiln.toml` (see `deploy/kiln.example.toml`): `enabled` (default off), `max_open` (default 5: the
  most issues open in `Proposed` at once, so the loop stops when nobody reads them) and `interval_hours` (default 24:
  the daemon's least time between a product's passes). Unknown keys are refused.
- The station's [prompt](../../reference/factory-config.md#station-prompts) is `ideate.md`; `crates/kiln-runtime/factory/agents` carries
  a copy of `deploy/ideate.agent.example.md`. The loop refuses without it.
- The daemon runs it only when `[ideate] enabled = true`, `linear.proposed` is set and names a state of the team, the
  agent file exists, and the `[runner]` and `[sandbox]` sections are there and a sandbox passes the self-check. A dry run
  needs neither `enabled` nor the agent file: it reads Linear, writes nothing, takes no lock and runs no station, and
  prints how many proposals are open and whether a pass would run.
- A lock file `ideate-<product>.lock` beside the database keeps two passes of a product from running at once
  (`another pass is running`; [how the name is made](../products.md#lock-files)). Each
  live pass records a row per product in the `ideate_passes` table. A Claude stop (API key refused, limit reached) ends
  that product's pass; the other products' passes run all the same.
- The loop runs for a product on the sweep when `interval_hours` have passed since a pass of that product last ended. Webhooks never wake it, and it
  cannot be run on demand. `[daemon] deadline_ideate_secs` (default 3600) is its watchdog deadline.

Unproven until the first live pass: `issues(includeArchived: true)` returning archived issues, which keeps old
cancelled proposals in the duplicate check; `claude --json-schema` accepting the ideate schema; the Linear `projectId` on
issue creation; the `Proposed` state lookup against a real team. Run a dry run first, then watch the first pass.
