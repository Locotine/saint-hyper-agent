---
name: swarm
description: Split a job among several agents at once, when its parts are independent. Costs more tokens.
---

# Swarm

1. **Decide whether to split.** It helps when parts can be done and checked alone: many files with the same change, several places to search, separate questions. It harms when each step needs the one before, or several parts edit the same files. In that case say so in one sentence and do the job alone.
2. **Plan** two to five parts, no more than are really independent. Each gets: its goal, what it may change (no file belongs to two parts), the facts it needs so that it does not search again, how it checks its work, and a short form for its answer. Settle shared interfaces yourself first.
3. **Start them together** with your own subagents. Use Saint threads only when the user asked for threads. Leave the model and effort alone unless the user named them.
4. **Keep the result yours.** Read what each one changed, not only what it says. Settle contradictions with a check that runs, then run the checks of the whole.

Report the result as one piece, which parts ran, and what failed or was left out.
