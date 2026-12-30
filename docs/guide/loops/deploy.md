# Running the deploy loop

The daemon runs the deploy loop (the `factory-deploy` skill's job) when the configuration has `[deploy] enabled = true`
(default off); a `[deploy]` section with a bad key keeps it from running too.

- `[deploy] timeout_minutes` (default 120, 1 or more) is how long after a merge its deploy may take to appear and finish;
  a run still going or missing after that is a failed deploy. `[deploy] file_fix` (default true) is the off switch for the
  fix a failed deploy gets (see [A failed deploy](#a-failed-deploy)): with `file_fix = false` no fix work item is filed, waited for, merged over
  a red `main` or used to close a batch, and a failed deploy is handed back and held as it was before. Any other key in
  `[deploy]` is refused.

## A failed deploy

A failed deploy hands its work items back as before: each gets the label `linear.labels.deployFailed`, the record
`**Factory · handed back** (deploy)` with the reasons, and a move back to the working state. The merge loop then
dispatches nothing while a merged work item carries the label; a person clears it by removing the label. No stop is
recorded for a deploy failure.

The deploy loop also files **one Urgent fix work item** for the batch: priority Urgent, in the intake state, so it goes
through the whole line (triage, plan approval and the rest) like any work item, related to every work item of the batch. Its
title names the merge commit and the batch's first work item, and its description lists the batch and why the deploy failed.
The loop finds an earlier filing by title and relation, so a rerun or another pass files it once. It then posts
`**Factory · deploy-fix** <fix identifier>` on each work item of the batch.

The record is what stops a second filing: it is posted on every work item the fix is related to (and on the first of the batch
if a relation failed everywhere), and a relation that failed is retried on the next pass, with the failure named in the pass's
errors. A pass that stopped between the hand-back and the fix files the fix on the next pass, but only when the hand-back is
less than 24 hours old: older failures are not fixed retroactively.

When a work item has that record and the fix is Done in the tracker **and has its own trusted `deployed` record** (the fix went
out through the line), the loop removes the `deployFailed` label, posts on the work item
`**Factory · deployed** <the fix's run> (with the fix <fix>)`, moves it to Done, removes the feasible label and removes its
worktree. A closed work item is never closed with its fix twice. A fix that is Canceled (or any closed state other than Done),
that cannot be found, or that is Done with no `deployed` record of its own (closed by hand) leaves the batch for a person and
says which in the pass's errors; it is never closed silently. A fix whose state cannot be read waits for the next pass.

**A failed Deploy job leaves `main` red, and only the batch's own fix may merge over it.** After a failed Deploy job (not a
failed site check, and not a timeout, which leave the run green) the newest Postsubmit run on `main` is red, and the merge
loop, and step 7.1 of the integrate runbook, refuse to merge on a red `main`. There is one exception, the same rule in both
places. All of this must hold, and anything that cannot be read is a no:

- the newest Postsubmit run ended `failure` (only that conclusion counts: a cancelled or timed-out run, or one without a
  conclusion, blocks everything), and its commit is the failed batch's merge commit;
- `main` is still at that commit. The pass asks `origin` before it dispatches the fix, and when `main` has moved it says so,
  builds nothing and records no stop: the next pass finds the newer run. Step 7.1 compares the commit the integration
  branch was built on;
- a person removed the `deployFailed` label from the batch's work items (see below), and every merged work item not yet
  deployed that the pass reads, of this batch or an older one, has a trusted `deploy-fix` record, posted since its newest
  merge, that names a fix the tracker reports open. A fix that is Done, Canceled, missing or cannot be read is not open;
- the dispatch holds only the pull requests of that batch's fixes. Every other approved pull request waits, and the report
  says so. A search for the work item that breaks CI waits too, unchanged; a fix that is red in CI is handed back;
- the red commit was not itself merged over a red `main`: a second red run in a row blocks, whatever fix was filed for the
  fix. The database remembers this (the `merge_over_red` table), so it holds after the first batch is Canceled or too old to
  be read. The integration PR is noted before it is merged, and nothing merges when that fails; its merge commit is filled in
  after, or asked of GitHub by a later pass when the pass was killed in between. When the table or GitHub cannot be read,
  the red `main` blocks (see [Clearing a stop](merge.md#clearing-a-stop) for what to do then). A merge a person makes by hand
  is not in the table: only the next check covers it;
- the failed batch holds no work item that a `deploy-fix` record names as a fix. This second check needs no database. It also
  blocks a first red run when the failed batch holds an item that fixed something earlier and merged normally: the safe
  direction, and a person does the hand step;
- `[deploy] enabled` and `file_fix` are on and the `[deploy]` section has no bad key.

"Second red run" means a run of a second commit. A re-run of the same commit that ends red again is the same failure: it does
not use up the exception, and the fix may still merge. This is deliberate.

The pass reads "every merged work item" as the ones in the review or working state, and the Done ones updated in the last seven
days; an older or Canceled one is not looked at. It reads the state of each fix once, and step 7.1 judges again from that
reading, though it reads the run, the approvals and `main` afresh. So a fix Canceled in the tracker while the integration run is
going can still merge, at worst as a pull request a person approved at its head, with green CI.

The fix still needs all a pull request needs: a person's approval of its head, green CI, the tests on the integration branch.
In any other case a person does the hand step: merge the fix's pull request by hand and push, or, when the failure was
transient, re-run the Postsubmit workflow until it is green. Step 7.1 records a stop when it finds `main` red outside the rule;
when `main` moved during the pass, the stop says that the red run is of another commit than the batch was built on.

A person clears a failure by removing the `deployFailed` label. The merge loop then counts that work item as an acknowledged
failure, not as a merge waiting for its deploy (see [Running the merge loop](merge.md)), so approved batches may
merge once `main`'s newest Postsubmit run is green, and the fix alone while it is red. The deploy loop, finding the failure
cleared and no run on `main` yet that carries the merge, waits (`waiting for a run after the cleared failure`) instead of handing the batch back again; the run of
the fix that follows is the one that deploys the batch, and its `deployed` record names both runs.
