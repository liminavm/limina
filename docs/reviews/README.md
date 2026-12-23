# Design reviews

A design review asks whether the shape of the code is still right, given the defects it has had and
the work that comes next. It is not a hunt for bugs in one diff, though it finds some.

The same process serves limina, the libkrun fork, and the Rust projects under limina: virglrs,
Cardea and janus. Each of those three has a `REVIEW.md` with its own risky patterns and exceptions.

**When:** at the end of each milestone or large piece of work, and on request. It covers the
commits since the last review, and looks past the diff where the question needs it.

## What it is held against

Without something written down, a reviewer can only offer opinions. For limina:

- `CLAUDE.md`: the core tenet, the two-tier guarantee, the conventions.
- `docs/disciplines.md`: how we fix, test and claim things.
- The design documents: `docs/design/`, `docs/graphics.md`, `docs/input-and-windows.md`. They say
  what is true now, so a document the code contradicts is a finding too.
- [`risky-patterns.md`](risky-patterns.md): shapes that have cost limina real bugs.
- [`exceptions.md`](exceptions.md): what we do differently on purpose, and what pins each case.

## Three reviewers, one focus each

They run in parallel and change nothing.

- **Overall.** Does the design need to change, given what was learned? Group the defects fixed since
  the last review by cause. Which groups share a shape the types still allow?
- **Ahead.** Given what is to be built next (`docs/roadmap.md`, `docs/hardening-backlog.md`), should
  the design change now?
- **Tenets.** Does the code keep the spirit of the documents above? Is each recorded exception still
  true, and is one missing?

Each also looks for complexity that exists only for testing: a public knob, trait or parameter that
production never varies.

## Rules for a reviewer

- Work at the fixed base and head commits given, in every tree named.
- Read the last review first. Do not repeat what was acted on or declined without new evidence, and
  then say what is new.
- Evidence is `path:line` that was read at the head commit.
- To claim that something is absent, name the search that would have found it, and a control that
  shows the search works.
- Run nothing: no builds, no VMs, no git state changes. Where only a run can settle a claim, name
  the run.
- At most eight findings, the most important first. Few is a fine result.
- Say what holds up and how that was checked, and what was not covered.

A finding has a title, a kind, a severity (high, medium, low), its evidence, a concrete scenario in
which something goes wrong, and a recommendation. The kinds:

| Kind | Meaning |
|---|---|
| `bug` | wrong by any standard |
| `mismatch` | differs from its reference: the specification, the Linux driver's expectation, the C renderer, or our own design document |
| `design-change` | restructuring that needs the owner's decision |
| `cleanup` | local quality, no change in behaviour |

## A second agent tries to refute

One verifier per focus takes the findings and tries to break each: it reads the cited code, traces
whether the scenario can happen, and checks whether a test, a document or an earlier decision covers
it. It adds no findings of its own. It answers `confirmed`, `partly`, `refuted` or `needs-a-run`
(naming the run), and corrects the kind, severity and recommendation where they are wrong.

That makes six agents for a full review.

## Acting on it

1. **A finding is a hypothesis.** Re-read it at its lines and reproduce it by running the code
   before fixing it. Neither the reviewers nor the verifiers ran anything.
2. **Bugs, mismatches and cleanups are fixed without asking**, each by `docs/disciplines.md`: a test
   seen to fail first, and a sabotage entry for an invariant.
3. **Design changes go to the owner**, written up with a recommendation.
4. **Review the fixes.** One read-only pass over the round's fixes: each is a new design.
5. **Save the review whole** as `docs/reviews/<date>-<topic>.md`, with every verdict and what became
   of each finding. The next review reads it. A weakness in someone else's code that is not public
   yet stays out of the file, as `docs/upstreaming/patch-diligence.md` requires.
6. **Update the two lists.** A new class of bug goes into `risky-patterns.md`; a decision to differ
   goes into `exceptions.md` with its test.

## Running it

`scripts/reviews/design-review.workflow.js` runs the six agents; its header describes the arguments.
`docs/claude-code.md` says how to start it. Without that harness, the sections above are the brief to
give each reviewer.
