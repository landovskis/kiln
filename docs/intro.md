---
slug: /
title: Kiln
---

# Kiln

Kiln is the coordinator of a **software factory**: a line of agents that takes a work item from an issue tracker to a
deployed change in a repository. Kiln is one long-running program, written in Rust, that chooses the work, runs each
agent in a sandbox, checks what it produced, opens and merges pull requests, and watches the deploy.

Models do the agents' jobs. Everything around them is ordinary code: **no model decides whether something is done**, and a
person still approves where a wrong decision is costly.

```mermaid
flowchart TD
    T[(Tracker)] --> I[Intake] --> P[Plan] --> B[Implement] --> M[Merge] --> D[Deploy] --> X((Done))
    P -. approve the plan .-> H([Person])
    M -. approve the pull request .-> H
    B -. hand-back .-> H
    ID[Ideate] -. proposals .-> T
    F[Feature] -. tasks .-> T
    F -. answer, approve the specification .-> H
```

Today the tracker is Linear, the code host is GitHub and the served product is
[CityLoom](design.md#todays-tracker-code-host-and-product).

## Where to start

| You want to | Read |
| --- | --- |
| Understand how the factory works | [Concepts](getting-started/concepts.md) |
| Set Kiln up on a machine | [Installation and set-up](getting-started/installation.md), then [Your first run](getting-started/first-run.md) |
| Keep it running | [The operator's guide](guide/running.md) |
| Know what you have to do as an approver | [The delivery line](guide/delivery-line.md) |
| Look up a setting or a command | [Configuration](reference/configuration.md), [Command line](reference/cli.md) |
| Change Kiln | [Development](contributing/development.md), [Architecture](contributing/architecture.md) |

## What is proven

Much of Kiln has run only against fakes. Each guide page ends with, or names, what is **unproven until the first live
pass**. Start every loop with a dry run and watch its first live pass.
