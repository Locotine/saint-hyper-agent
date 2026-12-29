---
name: garden
description: Tidy the code in small safe steps without changing what it does - dead code, copies, stale comments and docs.
---

# Garden

Tidy the part the user names after the command, or else the files changed most in recent commits. Behavior stays exactly the same.

1. Run the project's checks first: its scripts, or else its test files directly. When tests fail, report that and stop. When there are none, write a small one for what you touch.
2. Look for: code nothing uses, copies of the same logic, names, comments and docs that are no longer true, needless layers, tests that test nothing. Search for uses in strings, configuration and public interfaces before you call something unused.
3. Choose the few that help most, about five. Skip matters of taste, and leave files with changes that are not committed alone.
4. One small step at a time, and run the checks after each. Undo a step that breaks something. Before you merge copies, compare them line by line: a small difference is often on purpose. Keep it, or ask.
5. When the same mess would come back, propose one lint rule or test against it.

Do not commit unless asked. Report what you removed or merged, the lines saved, the checks, and what is worth doing next. When you find a bug, report it instead of fixing it here.
