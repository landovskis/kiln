# Merge Attention into Overview

## Intent

Attention and Overview show largely the same thing: Attention's "Decide" list is Overview's "Waiting for you", with less
detail. One page should hold both.

## Goals

- Overview shows everything Attention showed that it does not already show.
- One endpoint, `/api/overview`. `/api/attention`, the Attention screen and its nav link are removed.
- What needs a person is at the top of the page.

Not goals: any new kind of row, any action from the GUI, a restyle.

## Approaches

1. **One full merge** (chosen): one page and one endpoint; one place computes what needs attention.
2. Merge but drop "No action": less on the page, but a usage-limit wait would show only as `implement limit_reached` on
   a project card.
3. Front end only, Overview polling both endpoints: smaller, but two endpoints keep computing the same list.

## Design

Page order:

```
Overview
  Last recorded ...
  Waiting for you   (as today)
  Check             (hidden when empty)
  Running now
  Projects
  Limits
  No action         (hidden when empty)
```

- `kiln_api::Overview` gains `check` and `no_action`, both `Vec<AttentionRow>`. `AttentionRow` and `Link` stay; the
  `Attention` type goes. `waiting` is the old "Decide".
- `check` holds unknown places and hidden-test judging with no result. `no_action` holds provider usage limits.
- Two old "Check" rows are dropped as repeats: unlisted projects (Overview's note says it) and nothing recorded lately
  (the freshness line warns, including when nothing was ever recorded).
- "Check" and "No action" titles keep their counts, as in "Check (2)". Rows look and link as they did.
- `#/attention` opens Overview, as `#/morning` does. `/api/attention` answers 404.
- Nav: Overview, Pipeline, Health.
- `docs/coordinator.md` and `docs/design.md` no longer name an attention list.

## Constraints

Test first. Existing guarantees move with the rows, not away: hostile text stays text, unchecked links never become
anchors, unconfigured projects' issues are not named, and the judging and store-error tests that call `/api/attention`
call `/api/overview`. `just check` passes.

## Left to the builder

Where the row-building code and its tests live after `views/attention.rs` and `kiln-gui/src/attention/` are removed.
