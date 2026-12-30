# Running the deploy loop

The daemon runs the deploy loop (the `factory-deploy` skill's job) when the configuration has `[deploy] enabled = true`
(default off); a `[deploy]` section with a bad key keeps it from running too.

- `[deploy] timeout_minutes` (default 120, 1 or more) is how long after a merge its deploy may take to appear and finish;
  a run still going or missing after that is a failed deploy. `[deploy] file_fix` (default true) is the off switch for the
  fix a failed deploy gets (see [A failed deploy](#a-failed-deploy)): with `file_fix = false` no fix work item is filed, waited for or used to
  close a batch, and a failed deploy is handed back and held as it was before. Any other key in `[deploy]` is refused.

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

**A failed Deploy job leaves `main` red, and the fix cannot merge by itself.** After a failed Deploy job (not a failed site
check, and not a timeout) the newest Postsubmit run on `main` is red. The merge loop, and step 7.1 of the integrate
runbook, refuse to merge on a red `main`, so the fix's integration pull request is refused too, whoever cleared the label.
A person has to do one hand step: merge the fix's pull request by hand and push, or, when the failure was transient, re-run
the Postsubmit workflow until it is green. A failed site check or a timeout leaves the run green and needs no such step.
The smallest safe rule for a future change, not built: accept a red newest run only when its head sha is the failed
batch's merge sha, every merged work item not yet deployed has a `deploy-fix` record naming an open fix, and the dispatch
then holds only that fix's pull request (not a batch built from others).

A person clears a failure by removing the `deployFailed` label. The merge loop then counts that work item as an acknowledged
failure, not as a merge waiting for its deploy (see [Running the merge loop](merge.md)), so approved batches, the fix among them, may
merge once `main`'s newest Postsubmit run is green. The deploy loop, finding the failure cleared and no run on `main` yet that
carries the merge, waits (`waiting for a run after the cleared failure`) instead of handing the batch back again; the run of
the fix that follows is the one that deploys the batch, and its `deployed` record names both runs.
