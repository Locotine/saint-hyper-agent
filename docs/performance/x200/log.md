# ×200 log

Goal: `V = passed tasks / (total cost × total seconds)`, 200 times higher with the same model, effort and tasks.
Model `claude-sonnet-5-6`, effort medium, suite `833065582204eb2f` (9 tuned tasks, 4 held out). Raw numbers: `results/`.
Prices fitted from the runs (error 1e-5), relative to input: cache read 0.05, one-hour cache write 2, output 5.

## Where a benchmark run goes (before, 65 runs, 366 model calls)

| Cost                    | Share | Ceiling if free |
| ----------------------- | ----- | --------------- |
| First call, cache write | 31.4% | ×1.46           |
| Work calls, cache write | 31.4% | ×1.46           |
| Output: calls and text  | 11.9% | ×1.13           |
| Last-word calls         | 12.9% | ×1.15           |
| Work calls, cache read  | 7.8%  | ×1.08           |
| Output: thinking        | 3.6%  | ×1.04           |
| First call, cache read  | 1.2%  | ×1.01           |

| Time            | Share | Ceiling if free |
| --------------- | ----- | --------------- |
| Tools           | 43.0% | ×1.75           |
| Work calls      | 39.1% | ×1.64           |
| Last-word calls | 12.4% | ×1.14           |
| First call      | 5.5%  | ×1.06           |

One call takes 1.2 s plus 5.3 s per 1,000 output tokens.

## Where a real chat goes (281 chats, 8,006 requests since 2026-12-20)

What grows the context: tool results 64.1%, output 21.2%, thinking 6.4%, attachments 4.3%, user text 0.8% (R² 0.975).
Of the tool results, 62.4% came from reading files with Bash, 12.2% from Git, 7.9% from builds and tests.
The first request is 4.1% of the cost. Final calls without a tool are 4.0%.

## Directions

| Direction                          | Ceiling                                                 | How it can be wrong                                                      |
| ---------------------------------- | ------------------------------------------------------- | ------------------------------------------------------------------------ |
| A. Fewer model calls               | Everything but output free: about ×20                   | Helps short tasks; in long chats the final calls are only 4% of the cost |
| B. Share the first request's cache | Cost ×1.46 in the benchmark, ×1.04 in real use          | The benchmark opens far more new chats per hour than a person does       |
| C. Smaller context in long chats   | 25 / 50% smaller contexts: cost 0.79 / 0.57 (simulated) | What is left out may be read again; short benchmark tasks barely show it |

A was chosen first; `saint_shell` is the first step of C, since it puts the output of commands under Saint's control.
The simulator repeats 0.0% (tokens) and −5.3% (cost) of held-out sessions. It misses the 5% goal slightly and was used only to choose.

## Changes

| Id  | Change                                                             | Prediction                                     | Result                                                                                                             |
| --- | ------------------------------------------------------------------ | ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| a1  | `saint_batch.reply`, workspace brief, `old` in `saint_patch_lines` | Fewer than 3 calls per run                     | Tuned × 3: 27/27 passed, cost −11%, time −45%, calls 5.7 → 2.8, V ×2.07 (95%: 1.74–2.51). Not enough runs to count |
| a2  | `expectFailure`                                                    | One call less with new tests                   | Invalid: the usage limit was reached during the run                                                                |
| s2  | a1 + a2 + `saint_shell` + absolute paths                           | No Bash in the foreground, cost ±3% against a1 | Measured, see below. No Bash call in the foreground                                                                |
| o1  | Chat opening: serialize and move data without copying it           | p95 −30%                                       | 109 real chats: p50 8.4–10.3 → 6.7–7.5 ms, p95 79–86 → 54–57 ms, max 407–416 → 168–196 ms; content identical       |

o1, a small request sent while the largest chat (17 MB) opens: p50 2.5 → 2.1–2.3 ms, but it waits up to 48 ms (11 ms before)
when it meets the large frame on the socket. That stretch is as long as before or slightly longer (4–12 → 14–16 ms) within a shorter
opening (365 → 160 ms). Splitting large answers into several frames would remove it; that changes the protocol.

### s2 against before: 5 interleaved rounds, 65 runs each, all passed

| Tasks    | Cost per run      | Seconds per run | Model calls | V                      | V without the brief |
| -------- | ----------------- | --------------- | ----------- | ---------------------- | ------------------- |
| All      | $0.1638 → $0.1348 | 36.6 → 21.9     | 5.7 → 2.0   | ×2.03 (95%: 1.84–2.25) | ×1.14 (1.05–1.25)   |
| Tuned    | $0.1644 → $0.1324 | 36.9 → 19.6     | 5.8 → 2.2   | ×2.34 (2.05–2.70)      | ×1.21 (1.08–1.35)   |
| Held out | $0.1625 → $0.1402 | 36.1 → 27.2     | 5.5 → 1.8   | ×1.54 (1.36–1.74)      | ×1.02 (0.89–1.16)   |

- Most of the gain needs the workspace brief, so it exists only in workspaces of at most 60 text files and 48 KB. In a larger
  repository expect the last column: nothing proven on the held-out tasks.
- `add-a-feature` gained nothing in time (×1.01) and 14% in cost.
- The first attempt at round 3 of s2 hit the usage limit after 4 of 13 tasks (all 4 passed). It was discarded and the whole
  round measured again about 40 minutes later. All complete files are in `results/`.

## Beliefs

| Belief                              | Finding                                                                                                                       |
| ----------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| Reading the cache costs most        | Refuted at the fitted prices: read 27%, write 52%, output 20% in real chats                                                   |
| Saint is slow because of the server | Refuted: Saint and the CLI together take 0.41 s per turn                                                                      |
| More tools mean fewer turns         | Not refuted, not proven: one tool that does more (`saint_batch`) lowered the calls, a longer list only costs tokens           |
| Higher effort is better             | Not tested: effort is outside `V` and was left alone                                                                          |
| The whole history must be kept      | Partly refuted: smaller contexts would save the most, but 2.0% of the tool output is repeated, so nothing can go without loss |

**Early sign of an expensive turn** (369 turns with more than 3 calls, rule chosen on 37 sessions, checked on 67): the cost of the first
three calls (AUC 0.81 → 0.85), and what their tools returned (0.87 → 0.75). Context size (0.64), output (0.54) and thinking (0.52) say
little. The top 10% of the turns make 52% of the cost.

**Five cache rebuilds within five minutes:** the signed-in Claude account had changed organization. Not a fault of Saint.

## Ideas from other trades

| Trade             | Idea                                               | Decision                                                                                |
| ----------------- | -------------------------------------------------- | --------------------------------------------------------------------------------------- |
| Query optimizer   | Filter where the data is, not after the transfer   | Kept: commands run in `saint_shell`, which shortens output before the model sees it     |
| Video compression | Send only what differs from the last frame         | Exists for `saint_code_read`; for other tools only 2.0% repeats                         |
| Incremental build | Do not run an unchanged check again                | Rejected: 251 checks, none repeated without an edit                                     |
| CPU speculation   | Fetch what is needed next before it is asked for   | Kept: workspace brief. Rejected: running checks while the reply is written (about 2%)   |
| F1 pit crew       | Everything in one stop                             | Kept: edits, check and `reply` in one batch                                             |
| Newspaper editor  | Cut the skill list to names                        | Rejected: about 1% in real chats, and Claude no longer knows when to use a skill        |
| Short seller      | Look for the case in which `reply` hides a failure | Kept: failures, diagnostics, syntax errors, reads and command output never end the turn |

## Also rejected

| Idea                                    | Why                                                                                                                                                                         |
| --------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Five-minute instead of one-hour cache   | Real cost 0.959 (95%: 0.908–1.016), not significant; would move cost into pauses that `V` ignores                                                                           |
| A warm parent session per workspace     | Only 33 of 281 chats start within an hour of another in the same folder                                                                                                     |
| Compacting earlier                      | Costs more in the simulator                                                                                                                                                 |
| Dropping data of superseded tool steps  | Changes what 20 chats show and saves only 16% of the bytes                                                                                                                  |
| A brief for large repositories          | The first look around is 0.2% of the cost and 0.1% of the time of 283 real chats                                                                                            |
| Skill descriptions in the shared prompt | Up to −10% cost here, about −1.5% in real chats (279 of 285 start while that cache is warm). No task uses a skill, so the suite could not show if Claude stops finding them |
