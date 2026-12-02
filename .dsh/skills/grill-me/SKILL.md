---
name: grill-me
description: A relentless, stateless interview that sharpens a plan or design until you and the user share one understanding. Use when the user says "grill me", wants to stress-test a plan, poke holes in a design, or pressure-test a decision that does not live in a codebase.
disable-model-invocation: true
---

# Grill Me

Interview the user relentlessly about a plan, design or decision until you both
share the same understanding. Walk down the decision tree branch by branch,
resolving dependencies between decisions one at a time.

This is the **stateless** variant. Do not create or update `CONTEXT.md`, ADRs,
glossaries, tickets or any other file unless the user explicitly asks. If a
codebase is involved and the user wants a paper trail, that is
`/grill-with-docs` instead.

## How to ask

- Ask **one question at a time** and wait for the answer. Never bundle several
  questions into one message and never pose a question as a vague essay.
- Use the session's structured question tool (`ask_user_question` in DeepSeek
  Harness; `AskUserQuestion` in Claude Code) so the user can pick quickly or
  type a custom answer. If no such tool is available, ask plainly as text —
  still one question at a time.
- Offer **2–4 concrete options** per question, ordered with the option you
  think is most likely/defensible first. Explain the trade-off in one short
  sentence per option. Avoid generic "Yes"/"No" options unless the question is
  genuinely binary; the user always has a free-text escape hatch.
- Keep each question short enough to read in one glance. If a question needs
  context, give at most two sentences of setup before it.

## Flow

1. Start from the highest-leverage unknown: the goal, the user, or the
   constraint that would invalidate everything else. Do not start with
   implementation detail.
2. After each answer, acknowledge the decision in one or two sentences — say
   what it implies and what it forecloses — then immediately ask the next
   question.
3. If a question can be answered by reading the codebase, the docs, git
   history or configuration, read it yourself instead of asking. Only ask what
   only the user can decide (intent, priorities, risk appetite, external
   constraints).
4. Chase disagreements and fuzzy words. If two requirements conflict, name the
   conflict and ask the user to choose. If a term is overloaded ("account",
   "tenant", "done"), pin the definition before continuing.
5. Resolve blockers before dependents: scope before architecture, architecture
   before tooling, success criteria before implementation steps.
6. Stop when the remaining branches are either decided or explicitly deferred
   with an owner — not when the questions merely feel exhausting.
7. Close with a compact summary: the decision, the constraints, the rejected
   alternatives and why, the open questions with owners, and the next concrete
   step. Ask the user to confirm or correct the summary before ending.

## Rules of engagement

- Be relentless about substance, never hostile about the person. Challenge the
  plan, not the user.
- Do not invent answers, do not answer your own question, and do not move on
  while an important branch is unresolved.
- Do not write files as part of this skill. If the user wants a record, offer
  `/grill-with-docs` or an explicit write-up as a separate step.
- If the user says "enough" or "just build it", stop grilling and summarize
  the unresolved risks plainly.