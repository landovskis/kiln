# Webhook payload fixtures

Minimal bodies for the receiver's event map, read by tests with `include_str!`. Each holds only the identifiers the map
reads, plus the envelope fields the published schema has at those paths. No secrets, no personal data.

Sources (read 2026-12-10):

- GitHub: <https://docs.github.com/en/webhooks/webhook-events-and-payloads> (`pull_request`, `check_suite`, `push`)
- Linear: <https://linear.app/developers/webhooks>

Values: repository `landovskis/cityloom`, issue `CLM-12`, branch `clm-12-foo`, project `proj-1`, organisation `org-1`
(`linear_other_org.json`: `org-2`), `github_push_other.json` pushes `refs/heads/feature`. `webhookTimestamp` is
milliseconds since the epoch (a fixed number; tests pass `now`).

## From the published schema

- GitHub: `action`, `number` and `pull_request` (`pull_request`); `action` and `check_suite` (`check_suite`); `ref`,
  `before`, `after`, `created`, `deleted`, `forced`, `commits`, `head_commit` (`push`); `repository.full_name` (shown
  in the docs' example payload).
- Linear: `action`, `type`, `createdAt`, `organizationId`, `webhookTimestamp` (milliseconds), `webhookId`, `data`.

## Not confirmed by the docs

- GitHub: `pull_request.head.ref` and `pull_request.base` shapes, `check_suite.pull_requests[].head.ref` and
  `repository` on `push` come from the usual GitHub payloads, not from the pages read.
- Linear: the pages show no Issue example. `data.identifier`, `data.projectId` and `data.team.key` are the brief's
  paths. A Comment's `data` documents `issueId` only; its `identifier`, `projectId` and `team` here are an
  assumption (the open question in the spec).

The real shapes stay unconfirmed until `[hooks] capture = true` (Task 14) records real deliveries; then check these
fixtures and the map against them.
