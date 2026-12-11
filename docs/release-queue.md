---
type: runbook
description: One-off actions a release does not do by itself, in the order they run.
links:
  - rel: part-of
    to: CLAUDE.md
---

# Release queue

One-off actions a release does not do by itself: a step to run after a release ships, a step to re-run, an order between two releases. Whoever releases reads this first and runs every entry the release makes due, in order, then deletes it once its Verify passes. Something every release must do belongs in the release recipe instead.

Each entry is a `###` heading with **Due**, **Action**, **Why not automated**, **Check** and **Verify**.

Nothing queued.
