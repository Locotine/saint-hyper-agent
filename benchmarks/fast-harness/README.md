# Saint benchmark

Runs small coding tasks through a real `saint-server` binary and records, per task, whether it was solved, what it cost, and how many model and tool calls it took. Use it to see whether a change to Saint (instructions, tools, output trimming) makes the same model cheaper or worse.

## Compare two versions

```sh
# Once per version, with the same model and effort.
node scripts/benchmark-saint.ts --server ../saint-2.0.4/saint-server --model claude-sonnet-5-6 --repeat 5 --max-cost-usd 3 --out before.json
node scripts/benchmark-saint.ts --server target/release/saint-server --model claude-sonnet-5-6 --repeat 5 --max-cost-usd 3 --out after.json

node scripts/benchmark-saint.ts --compare before.json after.json
```

The comparison is a Markdown table. It says so when the two files are not comparable, or when there are too few runs to trust a small difference.

| Option                              | Meaning                                                                                                     |
| ----------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `--server`                          | The `saint-server` binary to measure (`.exe` on Windows)                                                    |
| `--model`, `--effort`, `--provider` | What every compared version uses. The provider is `claudeAgent` unless you name another                     |
| `--max-cost-usd`                    | Required with a real model. No new task starts once this much was spent; the running one may go over it     |
| `--repeat`                          | Runs per task (1). Use 5 or more to compare                                                                 |
| `--tasks`                           | Only these task ids, separated by commas                                                                    |
| `--suite`                           | `suite` (default) or `large`, whose workspace is too large for the brief Saint sends                        |
| `--group`                           | `tuned`, `held-out`, or `all` (default). Never tune a change on the held-out tasks                          |
| `--parallel`                        | Tasks at the same time (1). Compare only results measured with the same number and an equally busy computer |
| `--timeout-minutes`                 | Limit per task (10)                                                                                         |
| `--label`, `--out`                  | Name shown in the comparison, and where to save the result                                                  |
| `--fake`                            | A stand-in CLI that solves every task, to try the benchmark for free. Needs `bun` on Windows                |

## What it does and does not measure

- Each benchmark starts its own server with an empty data folder and a free port. It never opens your Saint data. Tasks run with full access inside temporary folders that are deleted afterwards.
- A real model uses the account and the global settings of the CLI signed in on this computer, and consumes its quota.
- Cost comes from the provider. Codex and others that report none show `?`, and `--max-cost-usd` cannot stop them; use `--repeat` and `--tasks` there.
- Model calls are counted from Claude's session files, so they show `?` for other providers.
- The tasks are small. They show a change in overhead well and say little about long sessions.
- Some tasks are chats of several messages. The pauses between messages are not counted as time.
- `V` is passed tasks ÷ (total cost × total seconds). Read it next to cost, time and pass rate, which the table shows separately; a version that passes fewer tasks is not better, whatever its `V`.
- Every workspace of `suite` is small enough for the brief that Saint sends with the first message. In a large repository that part of a gain does not exist: measure `--suite large` too.

Tasks are in `tasks/suite.json` and `tasks/large.json`. Each one needs a `solution` that passes its own `check`; `scripts/lib/saint-benchmark.test.ts` tests that, and that the untouched files fail.

`results/phase2.json` and `phase3.json` are measurements of the former TypeScript tools and cannot be compared with this benchmark.
