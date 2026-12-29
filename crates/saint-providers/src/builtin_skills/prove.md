---
name: prove
description: Check a small, critical core completely, over every state up to a stated size. Slow; for logic that must not fail.
---

# Prove

For a small core where a mistake is expensive: locks, permissions, money, protocols, state machines. Work on what the user names after the command. When it is not small, choose its most critical part and say which. Do all steps in this turn; a mistake you find on the way is part of the result, not a reason to stop.

1. **State the claim** in one or two exact sentences: what must never happen, and what must happen in the end. Ask the user when the code does not settle it.
2. **Model** only what the claim needs: the states, the steps, and what other parties may do in between, including failure at any point.
3. **Check every state.** Use a prover or model checker that is already installed and fits. Otherwise write a small program that visits every reachable state up to a stated size and prints the shortest path to a violation. Merge states that are the same. Start at the smallest size, give every run a time limit of one minute, and grow only while it finishes; report the largest size that did. Do not install tools without asking.
4. **Tie the model to the code:** run the same sequences against the real code and compare. A proof about a model that differs from the code proves nothing.
5. Fix what the counterexample shows, and check again.

Report the claim, the sizes and the number of states checked, the result, and plainly what is not proven: larger sizes, and everything the model leaves out. Say "checked for all cases up to N", not "proven", unless a prover did it.
