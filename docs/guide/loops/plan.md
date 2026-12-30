# Running the plan loop

For every issue in the working state that carries the feasible label, waits on no person and has a counting feasible
record but no plan, the plan loop runs the planner station in a sandbox, checks the plan and posts the
`**Factory · plan**` record, or hands the issue back. It reads the queue's working state only and takes no new issue.

- It has its own switch: the daemon runs it only when the configuration has `[plan] enabled = true`, whatever `[intake]`
  says. The two loops are turned on and off apart, so planning can be held while triage goes on (the triaged issues wait
  in the working state) and the other way round.
- Each pass also does two jobs for the delivery line, before and after the planning (see [The delivery line](../delivery-line.md)): it
  releases the wait labels of work items a person moved out of `Handed Back`, and it sends the reminders of `[notify]`. A plan
  posted at or after `[plan] require_approval_from` moves the work item to `Plan Review` instead of leaving it in the working
  state. A dry run says which labels it would remove and sends no reminder.
- In a dry run it writes nothing, takes no lock and runs no station; it prints `would plan` for each issue a pass would
  plan.
- A lock file `plan-<product>.lock` beside the database keeps two plan passes of a product from running at once (a unit is
  a product, or the root repository when there are no products); it is not intake's lock, so a
  plan pass and an intake pass run side by side. Each live pass records a row in the database's `plan_passes` table and
  prints the `Kiln plan · last pass ...` status line. It also records a loop run (phase `plan`, in `loop_runs`) for each
  issue it planned, handed back, failed to plan or stopped on, its one task `plan` or `hand back`; a pass with no such
  issue records one finished run of item `pass`. The workbench's Plan column shows the newest. An intake pass records its
  runs the same way, phase `intake`, its task `triage` or `hand back`.
- It runs once per product, in its primary's clone, and needs what the intake pass needs (the `[runner]` and
  `[sandbox]` sections, Docker). A Claude login error or limit stops it the same way.
- Linear's issue and comment deliveries wake it with intake and implement; `[daemon] deadline_plan_secs` (default 3600)
  is its deadline.

Unproven until the first live pass (2b's live acceptance was skipped, and this is the first phase to run a model for
real): the `pkill` pattern on the `timeout ... claude` command line; Ctrl-C removing the sandbox; `timeout` in the
sandbox image; `claude --json-schema` accepting the triage schema and the planner's output shape; deny-glob and
compound-command behaviour; the Linear GraphQL fields for children and inverse relations;
Claude reaching the provider through the proxy with the real key (proven with a stand-in for the provider). A denied call
never runs and is noted in the run's `station_attempts` row; the run is judged by its answer.
