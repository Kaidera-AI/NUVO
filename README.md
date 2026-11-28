# NUVO

Kaidera's own AI harness, written in Rust.

NUVO runs AI Workers. It takes a work item from Kaidera's Cortex coordination
service, claims it, runs one model turn with guarded tools, and returns the work
with a receipt that can be checked independently of the worker that produced it.
It is headless first; a terminal interface follows.

**Status: pre-release. Nothing to install yet, and nothing here runs.**

This repository is the home of NUVO's source. The first release is in
preparation. When there is something to install, this file will say what it is,
which platforms it runs on, and the exact command that installs it. Until then,
no install command is offered here, because a command that fails is worse than
none.

## What NUVO is for

Every AI Worker today runs inside someone else's harness, and pays for it: no
guard the team can set, no standard receipt of what a run actually did, a
different boot and a different sandbox in each one, and a person in the loop
whenever a subscription runs out. NUVO is the answer to that list:

- **One work loop, in code.** Wake, take the oldest eligible row, claim it, run
  one turn, return with a receipt, repeat. Not a prompt that asks politely.
- **A receipt per run.** What was admitted, what was claimed, which model
  actually served, which tools were called, what changed, and how it ended.
- **A guard at every tool call.** The declared write set, deny by default, and a
  refusal that is recorded rather than swallowed.
- **Several subscriptions, one worker.** An account per worker, quota the lead
  can see, a switch at a turn boundary, and failover when one runs out.
- **Routing that follows the work.** The model and the harness can change
  without a code change, chosen by policy rather than by habit.
- **A feed you can search.** Every command, tool call, file edit and model call,
  attributed to the worker that made it.
- **Fusion when it pays.** Several models on one task, with a synthesis that
  names its sources, a gate before anything is applied, and a cost ceiling.

Headless first, terminal second, and usable standalone as well as alongside
Kaidera's other services.

## Licence

Apache License 2.0. The full text is in [LICENSE](LICENSE).

Attributions for the projects NUVO builds on are in [NOTICE](NOTICE). Every
project that shaped the design is listed in [CREDITS.md](CREDITS.md) with its
licence at the exact commit that licence was read at; the papers it learned
from are listed there by identifier, with their licence not checked.

## The name

The NUVO name is reserved by Kaidera AI. No package name is published or claimed
yet, so there is nothing on any registry to install or to trust under this name.