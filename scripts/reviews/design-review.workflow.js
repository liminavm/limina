export const meta = {
  name: 'design-review',
  description: 'Design review of a range of commits: three focuses in parallel, then one agent per focus tries to refute its findings',
  whenToUse: 'docs/reviews/README.md: at the end of a milestone or large piece of work, or when the owner asks',
  phases: [
    { title: 'Review', detail: 'one read-only reviewer per focus' },
    { title: 'Refute', detail: 'one verifier per focus, which adds no findings' },
  ],
}

// args:
//   project     what is reviewed, in a phrase ('limina, a macOS app that runs Linux guests')
//   trees       array of { path, base, head }: each checkout and the commits it is reviewed over.
//               One entry for virglrs, Cardea or janus; limina and its forks for limina
//   against     array of paths: the tenets, disciplines, design documents, risky patterns and
//               exceptions the review is held against
//   lastReview  optional path of the last review, for its depth and for what it settled
//   since       optional sentence on what the work since the last review was
//   next        what is to be built next, or the paths that say so
//   hints       optional { overall, ahead, tenets }: where to look, for each focus

const need = k => {
  if (!args || !args[k] || args[k].length === 0) throw new Error(`args.${k} is required; see the header`)
  return args[k]
}
const project = need('project')
const trees = need('trees')
const against = need('against')
const next = need('next')
for (const t of trees) {
  if (!t.path || !t.base || !t.head) throw new Error('each of args.trees needs path, base and head')
}
const hints = args.hints || {}

const COMMON = `You are part of a design review of ${project}.

The trees, and the commits under review in each:
${trees.map(t => `- ${t.path}: ${t.base}..${t.head}`).join('\n')}

The review is held against these; read them first:
${against.map(p => `- ${p}`).join('\n')}

${args.lastReview
    ? `The last design review is ${args.lastReview}. Read it for the expected depth and for what it settled. Do not repeat a finding that was acted on or declined unless there is new evidence, and then say what is new.`
    : 'There is no earlier design review.'}
${args.since ? `The work since: ${args.since}` : ''}

Rules:
- Read-only. Edit no file, commit nothing, change no git state in any tree. Other people and test runs share these checkouts.
- Build and run nothing: no cargo, no tests, no VMs, no ssh. Where only a run can settle a claim, name the run.
- Use no web tools and send nothing outside.
- Ground every claim in path:line evidence that you have read at the head commit (\`git show <head>:<path>\` if the checkout is elsewhere). Use \`git diff <base> <head> -- <paths>\` for what changed, and look past the diff where the design question needs it.
- Before reporting that something is absent, name a search that would have found it and a control that shows the search works.
- Kinds: "bug" (wrong by any standard), "mismatch" (differs from its reference: a specification, the driver on the other side, the implementation it replaces, or its own design document), "design-change" (restructuring that needs the owner's decision), "cleanup" (local quality, no change in behaviour). Severity: high, medium or low.
- A few well-evidenced findings beat many speculative ones: at most eight, the most important first. Finding little is a fine result.
- A weakness in someone else's code that is not public yet is named by its place only, not described.
- Within your focus, look also for complexity that exists only for testing: a public knob, trait or parameter that production never varies.`

const text = description => ({ type: 'string', description })
const KIND = { type: 'string', enum: ['bug', 'mismatch', 'design-change', 'cleanup'] }
const SEVERITY = { type: 'string', enum: ['high', 'medium', 'low'] }

const FINDINGS = {
  type: 'object',
  properties: {
    summary: text('What holds up and what does not, and how it was checked'),
    not_covered: text('What was not read or could not be settled'),
    findings: {
      type: 'array',
      maxItems: 8,
      items: {
        type: 'object',
        properties: {
          title: { type: 'string' },
          kind: KIND,
          severity: SEVERITY,
          evidence: text('path:line references and what they show'),
          scenario: text('A concrete case and what goes wrong in it'),
          recommendation: { type: 'string' },
        },
        required: ['title', 'kind', 'severity', 'evidence', 'scenario', 'recommendation'],
      },
    },
  },
  required: ['summary', 'not_covered', 'findings'],
}

const VERDICTS = {
  type: 'object',
  properties: {
    verdicts: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          finding: { type: 'integer', description: "The finding's number, as given" },
          verdict: { type: 'string', enum: ['confirmed', 'partly', 'refuted', 'needs-a-run'] },
          reason: text('What was checked and what it showed, with path:line; the run, if one is needed'),
          kind: KIND,
          severity: SEVERITY,
          recommendation: text('The better one if the recommendation is wrong; else empty'),
        },
        required: ['finding', 'verdict', 'reason', 'kind', 'severity', 'recommendation'],
      },
    },
  },
  required: ['verdicts'],
}

const FOCI = [
  {
    key: 'overall',
    prompt: 'Focus: does the overall design need to change, given what was learned since the base commits? Take the defects fixed in the range (`git log`, fix commits and `Fixes:` trailers), group them by cause, and ask which groups share a shape the types still allow. Say which of the risky patterns they belong to, and which belong to none. Check that the design documents still describe the code truthfully where you look.',
  },
  {
    key: 'ahead',
    prompt: `Focus: looking ahead, should the design change now? What comes next: ${next}. Ask what the next feature would have to touch in many places, which limits and waits hold on one path and not on another, and what was added on hot paths in the range (allocations, locks, lookups, formatting per frame or per command).`,
  },
  {
    key: 'tenets',
    prompt: 'Focus: does the code keep the spirit of the documents the review is held against? Over the range, look for: a fact with two owners; a lifetime mismatch patched with one more cleanup; a panic that a guest or another process can reach; `unsafe` outside its named places or without its reason; global mutable state; a behaviour fix without a test and an invariant without a sabotage entry; comments and documents that tell history. Check every recorded exception against the code: is it still true, does the test named really pin it, and which deliberate difference is missing from the list?',
  },
]

const results = await pipeline(
  FOCI,
  f => agent(`${COMMON}\n\n${f.prompt}${hints[f.key] ? `\n\nWhere to look: ${hints[f.key]}` : ''}`,
    { label: `review:${f.key}`, phase: 'Review', schema: FINDINGS }),
  (review, f) => {
    if (!review) return { focus: f.key, error: 'the reviewer returned nothing' }
    if (!review.findings.length) return { focus: f.key, review, verdicts: [] }
    const numbered = review.findings.map((x, i) => ({ finding: i + 1, ...x }))
    return agent(`${COMMON}\n\nYou verify; you do not review. Add no findings of your own. A reviewer produced the findings below. Try hard to refute EACH one: read the code it cites at the head commit, trace whether the scenario can really happen, and check whether a test, a document, a recorded exception or an earlier decision already covers it. Answer "refuted" when the evidence does not hold up, and "needs-a-run" when only running something could settle it, naming the run. Give the right kind and severity, corrected where the reviewer's are wrong. Return one verdict for each finding, by its number.\n\nFindings:\n${JSON.stringify(numbered, null, 1)}`,
      { label: `refute:${f.key}`, phase: 'Refute', schema: VERDICTS })
      .then(v => {
        if (!v) return { focus: f.key, review, error: 'the verifier returned nothing: every finding is unverified' }
        const missing = numbered.map(n => n.finding).filter(n => !v.verdicts.some(x => x.finding === n))
        if (missing.length) log(`${f.key}: no verdict for finding ${missing.join(', ')}`)
        return { focus: f.key, review, verdicts: v.verdicts, unverified: missing }
      })
  },
)
return results.map((r, i) => r || { focus: FOCI[i].key, error: 'this focus failed' })
