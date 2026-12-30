# A worker per product

## Why

The daemon has one worker thread per loop kind. A product's slow pass holds that loop's worker, so every other product's
work for the same loop waits behind it. Each loop also has one backoff record and one in-flight slot for all products, so a
product that panics backs the loop off for everyone.

The goal is that a slow product no longer delays the others. This is a request for isolation of *waiting*: one product's
long run does not hold up another product's run of the same loop.

## Goals, non-goals, anti-goals

Goals

- Each product's runs of a loop proceed whatever another product's run of that loop is doing.
- A panic, a refusal or a backoff in one product's loop leaves the other products' runs of it alone.
- A product's loops still run alongside each other, as they do today: its slow implement pass must not hold up its own
  merge or deploy.
- Behaviour inside one product is unchanged: same passes, same rules, same outputs, same locks protecting the same work.

Non-goals

- Isolation from a *hung* run. The watchdog still ends the whole process (exit 70) when any run passes its deadline, which
  interrupts the other products' runs too. Isolating that needs a process per product and is a separate project. What this
  design does change: the timeout is recorded against the culprit product's loop alone, so after the restart only that
  product is held back.
- A cap on concurrent work. Threads, Docker sandboxes and Linear/GitHub traffic now grow with the number of products. A
  `[daemon]` limit on concurrent runs is a possible follow-up, not part of this.
- New configuration keys. The loop switches, `[runner]` and `[sandbox]` stay one for all products.
- Picking up a product added to `kiln.toml` without a restart. Today a restart is needed for the receiver to learn a new
  Linear project; the same holds for new products.

Anti-goals (a failure even if it technically works)

- Two passes over the same repository at once, from a manual run, a second daemon or two workers.
- A wake-up that is lost, doubled or sent to the wrong product.
- A product's problem hiding in another's logs, or the workbench showing a loop's state for the wrong product.

## What exists today

- `LoopKind` (kiln-core `wake.rs`) has six kinds. The pure queue rules (`merge_into`, `next_due`) key rows by kind, project
  and issue. `Deploy`, `Merge` and `Ideate` are "global": `normalised()` drops their project and issue.
- `wakeups` and `daemon_loops` (kiln-api `store.rs`, `DAEMON`) store the queue and each loop's backoff, last run and last
  sweep. `daemon_loops` is keyed by kind alone. The workbench reads both (`server/daemon.rs`, `views/health.rs`).
- `spawn_workers` starts one thread per kind. `run_one` takes the oldest due row of its kind, runs it and records the
  outcome. `Slots` is a fixed array of six `Option<Running>`, one per kind. The watchdog reads it.
- `spawn_scheduler` queues one whole-loop wake per kind on each sweep.
- The receiver turns a delivery into wakes (`hooks_map::map_github`, `map_linear`). A GitHub delivery names one repository;
  a Linear one names a project (or none).
- `RealRunner` calls the loop's entry point. Each loop expands itself over the paired repositories (`git::repos::each`,
  `each_applicable`): intake, plan and ideate run once per product in its primary clone; implement, merge and deploy run
  once per repository.
- Each pass takes a lock file beside the database, one per kind (`implement.lock`, `deploy.lock`, ...). With workers
  running two products at once, those two products' passes would find the lock busy and be requeued, which is today's
  serialisation under another name.
- `ideate_passes` already records the product. `InfraFirst` runs the sandbox infrastructure preparation before every
  sandbox-making run.

## Approaches considered

- **A. One worker per product and loop kind (chosen).** Today's workers, multiplied by the products. The queue, backoff,
  slot and lock all gain a product. It fixes the starvation directly and keeps behaviour inside a product as it is. Cost:
  load grows with the number of products.
- **B. One worker per product running its loops in turn.** Fewer threads, but a product's slow implement pass would hold up
  its own merge and deploy. A regression from today.
- **C. A shared pool taking (product, loop) tasks.** Bounds total concurrency, but needs fairness rules, and a few slow
  products can still fill the pool. The largest rewrite for the least direct fix.

## Design (approach A)

### The unit

The *unit* a worker serves is a product, named by its `[[products]]` `name`. A repository that no product lists is its own
unit, named by its `owner/name` (as it is its own pass today). Without a `[workspace]` there is one unit, named by the
root's repository. These are my calls, made so that every repository belongs to exactly one unit.

The set of units is read at start-up, from the same configuration the daemon already loads.

- A repository belongs to at most one product: configuration loading already refuses a repository listed twice
  (`config/mod.rs`), so no two units share a repository, and a GitHub delivery maps to exactly one unit.
- A repository that a product lists belongs to that product's unit, including the one named by `--root`. The
  single "root repository" unit exists only when `kiln.toml` has no `[[products]]`.
- The unit's key, in the queue, in the state table and in logs, is its raw name. A name is turned into a file name
  (lowercase, every character outside letters and digits becomes `-`) only for the lock. The daemon refuses to start
  when two units' file names come out the same; only it takes these locks, so configuration loading does not check. (My call.)

### Wake-ups

`Wake` gains `product: String`. Every queued wake names a product; none is left open.

- Queue rules key on product as well: `same_key` compares it, and `covers` only lets a whole-loop wake absorb rows of its own
  product. A product's wakes never merge with, absorb or delay another's.
- `normalised()` still drops project and issue for global kinds, and keeps the product.
- The scheduler queues one whole-loop wake per product and loop. A sweep, a start-up sweep and a wake from sleep each do so.
  `last_sweep` is kept per (loop, product).
- The receiver maps a delivery to its product:
  - GitHub: by the repository the delivery names. A delivery for a repository no unit contains yields nothing, as now.
  - Linear: by the project id the delivery carries (`data.projectId`). Start-up already loads each product's team
    projects from Linear (`load_resolved`), and the receiver's project list is built from them today; it becomes a map from
    project id to product, built from the same source. A delivery that names a project gives one wake per loop for that
    project's product; one for a project the map does not know is dropped, as now, so a project created after start-up is
    still picked up only by the sweep until the next restart. A delivery that names no project (today a whole-loop wake for
    every project) gives one wake per loop for every product.
- `hooks_map` stays pure: the mapping tables it needs are passed in, as `Expect` passes its settings today.

### Storage

All changes are additive, as the daemon tables are today.

- `wakeups` gains `product TEXT`. Wakes queued before the upgrade have none: at every start-up the daemon marks any
  unfinished row without a product as done, and the start-up sweep replaces them with per-product wakes. The sweep queues a
  whole-loop wake for every loop, so every kind of lost wake is replaced; an issue-specific one waits at most for that
  sweep. Running the cleanup on every start is harmless, since only rows without a product are touched and the new binary
  queues none. (My call.)
- Going back to the old binary is not a supported path. It would still work, since every change is additive: the old
  binary ignores the new column and table, and finds its own `daemon_loops` rows stale and its closed wakes replaced by the
  sweep.
- Loop state moves to a new table keyed by (kind, product) with the columns `daemon_loops` has. The old table is left
  in place and no longer read; a backoff in force at upgrade is forgotten. (My call: carrying it over would add
  migration code for a state that lasts at most ten minutes.)
- The workbench's readers (`server/daemon.rs` pending wake-ups, `views/health.rs`) keep working. Showing the product there
  is optional and can follow.

### Workers, slots and the watchdog

- One worker thread per distinct (loop, product). It takes only rows of its loop and product, and reads only its own
  backoff. A loop that is not eligible for any repository of a product has no worker for it, as today.
- `Slots` is keyed by (kind, product) instead of a fixed six-slot array. `Running` carries the product.
- The watchdog finds the first running entry past its loop's deadline, records the timeout against that (kind, product),
  logs both, and exits as now.
- Panics are caught per run, as now; the backoff applies to that (kind, product) only.
- The shutdown drain (`InFlight`) counts attempts whatever their kind, so it needs no change.

### Running a loop for one product

- The runner passes the unit to the loop. `git::repos::roots` returns only that unit's repositories, so intake and plan
  (primary only), implement, merge and deploy (each repository) and ideate run over exactly that product.
- Ideate's "stop the pass after a product reports `stopped`" rule goes: each product's ideate runs on its own.
- `IdeateInterval` reads the last pass of the wake's product from `ideate_passes` and uses that product's `interval_hours`.

### Locks

The pass lock for each loop gets the unit in its file name (`implement-<unit>.lock`, the unit slugged for a file name).
Two workers of different products never contend; two passes of one product's loop still do. `warn_held_locks` checks every
unit's locks at start-up. The daemon lock is unchanged.

Kiln has no command that runs a loop by hand: `main.rs` runs only `notify once`, `metrics`, `proxy`, `gate-sandbox` and the
daemon. The daemon's workers are therefore the only takers of these locks, so renaming them leaves no manual run on the old
name. `notify.lock` stays one global lock: `notify once` is outside the six loops, and a pass that finds it held says
"another pass is running" and ends without a failure, so two plan workers reaching it at once is harmless.

### Shared work that is now concurrent

`InfraFirst` prepares the sandbox infrastructure before each sandbox-making run. With several workers it can be called
at once. It is serialised behind one mutex so two preparations never overlap. (My call; whether the preparation is already
safe to repeat is for the builder to check.) Sandboxes already run side by side today, one per loop kind, so what is new is
the same loop kind running for several products at once. The warm images take their own lock, and the credential proxy
and Docker are shared as before. If the builder finds one of them unsafe at that concurrency, the fix is to serialise that
step, not to add a cap: a limit on concurrent runs stays out of scope and is the follow-up if load becomes a problem.

### Observability

Log lines that name a loop name its product too (`the implement loop (Cityloom) ...`). Lines still never carry a wake-up's
contents or a secret.

### Documentation

`docs/guide/daemon.md` (the hang and backoff paragraph, the scheduling description) and `docs/guide/products.md` (what runs
per product) are updated to say workers are per product and a hung run still restarts the whole daemon.

## Testing

Test-first, as the repository requires. At least:

- the queue rules with products: same key only within a product; a whole-loop wake absorbs only its own product's rows;
- two products, one runner that blocks: the other product's run of the same loop completes meanwhile;
- a panic and a timeout back off one (kind, product) and no other;
- the lock paths differ by product and agree for the same product;
- the receiver's mapping from repository and from Linear project to product, including a Linear delivery with no project;
- the upgrade: old wake rows are closed and the start-up sweep queues per product; the new state table starts empty;
- the existing daemon tests (`equivalence_tests.rs` and the worker, scheduler, watchdog and shutdown tests) pass with a
  single product, which must behave as today.

## Left to the builder

- The exact shape of the changes to `LoopArgs`, `Restrict` and the loop entry points to carry the unit.
- How the product-to-repository and project-to-product tables are built and passed to the receiver.
- Whether `prepare_pass` is idempotent, and so whether the mutex is enough.
- The file-name slug for a unit and any collision handling.
- Whether anything else reads `daemon_loops` or `wakeups` (the grep found the workbench's two readers and `docs/design.md`).
