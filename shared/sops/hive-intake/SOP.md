# Hive job intake

Decide, from the recorded job request alone, whether it becomes a Hive job.
The decision is the `hive_intake.decide` capability: a pure function, so the
same request always takes the same branch. `llm.generate` appears once, as the
summariser; it cannot accept, repair, defer or reject a job.

Input (the trigger payload): the recorded request — `kind`, `project`,
`head_branch`, `base_branch`, `base_branch_exists`,
`depends_on_base_branch_creator`, `eligible_kinds`, `eligible_hosts`,
`preferred_models`, `brief`, `clauses`, `weekly_paid_usd`, `prefers_deepseek` —
plus `now`, the `{weekday, hour}` UTC instant the peak-window test reads. `now`
is an input, never a clock the decision reads, so the peak table is testable.

Every step must return the WHOLE request, not just its own field: the engine
pipes one step's output to the next, and step 1 reads the accumulated request
from exactly that payload.

Routing note: a `switch` bullet takes every port on ONE line, separated by `;`,
and the first matching port wins. An unmatched switch completes the run, so the
last port here is an explicit catch-all into step 6; step 6 then fails closed
(no `content` to record) rather than writing a decision nobody routed.

## Steps

1. **Decide the intake** - Evaluate the policy over the recorded request.
   `ask_operator` is evaluated before `reject` because a request over the
   weekly spend cap is legitimate work with a budget problem, not a rejected
   request; the operator decides whether to raise the cap or drop the job.
   - kind: capability
   - capability: hive_intake.decide
   - with: {}
   - input: {"type": "object", "required": ["job"], "properties": {"job": {"description": "the recorded job request"}, "now": {"description": "{weekday, hour} in UTC"}}}
   - output: {"type": "object", "required": ["decision"], "properties": {"decision": {"type": "string"}, "missing_clauses": {"type": "array", "items": {"type": "string"}}, "until": {"type": "string"}, "reason": {"type": "string"}}}
   - switch: ask_operator>$.steps.1.decision == "ask_operator">2; repair>$.steps.1.decision == "repair">3; defer>$.steps.1.decision == "defer">4; reject>$.steps.1.decision == "reject">5; accept>$.steps.1.decision == "accept">7; unroutable>>6

2. **Budget escalation** - Weekly paid spend is above 70% of the $200 budget.
   The work is fine; the money is not. The operator raises the cap, waits for
   the week to roll, or drops the job.
   - kind: checkpoint
   - policy: hive-intake-spend
   - prompt: Weekly paid spend is over the escalation threshold. {{steps.1.reason}} Approve only to dispatch this job anyway.
   - next: 7
   - on_failure: fail

3. **Repair the brief** - The request is missing required clauses. Name them
   exactly, add them to the brief, and re-submit. Nothing is dispatched from
   this path: a job with a brief that does not carry the workspace, forge,
   git-hygiene, zoder-approve and attribution clauses is not a job we run.
   - kind: checkpoint
   - prompt: This brief is missing required clauses and cannot be dispatched: {{steps.1.missing_clauses}} Add them and re-submit the request.
   - next: 6
   - on_failure: fail

4. **Defer to the end of the peak window** - The job prefers DeepSeek and is
   inside a UTC price-peak window. Wait for {{steps.1.until}}; do not dispatch
   now and do not switch the model to dodge the peak.
   - kind: checkpoint
   - prompt: Deferred to the end of the DeepSeek peak window. Retry after {{steps.1.until}}.
   - next: 6
   - on_failure: fail

5. **Rejected** - This request cannot become a job as written. Read the reason;
   a new request with the offending field corrected is a new run.
   - kind: checkpoint
   - prompt: Job rejected: {{steps.1.reason}}
   - next: 6
   - on_failure: fail

6. **Summarise the decision** - Write the operator-facing summary of what intake
   decided and which rule decided it. Summarise only; the decision is already
   made. Every path reaches this step, including the dispatch path: a job that
   was dispatched still gets its decision recorded and reported, and the
   summary names the job id step 7 returned.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this job-intake decision for the operator: the decision, the rule that produced it, and the job it was about. Do not re-decide and do not recommend a different outcome.", "system": "You report a decision that has already been made. Never change it, never re-decide, never approve, never clear a gate, never dispatch and never send anything.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 8
   - on_failure: goto:8

7. **Dispatch the job** - Submit the accepted job to the Hive bus. The routing
   fields are authored here, never taken from the run payload, so an event
   cannot redirect where work runs. The three per-job fields the adapter reads
   from the payload (`submitter_urn`, `head_branch`, `description`) come from the
   `accept` output, which is why that output carries them at the top level.

   Known limitation, recorded rather than worked around: `eligible_kinds`,
   `eligible_hosts` and `preferred_models` are also routing fields, and the
   adapter refuses them from a payload, so this step's static `with` cannot
   carry a per-job value for them. A job whose routing differs from this SOP's
   defaults would dispatch with the defaults, not with what intake decided.
   Nothing is deployed in this phase, so no wrong job can be created; the fix is
   in the adapter's plane split (per-job routing allowed from the payload,
   `kind`/`project`/`repo` still authored) and is an open question in the
   phase-2 report.
   - kind: capability
   - capability: hive.job_create
   - with: {"kind": "code-edit", "project": "zeroclaw", "repo": "zeroclaw-labs/zeroclaw", "base_branch": "master"}
   - output: {"type": "object", "required": ["job_id", "kind"], "properties": {"job_id": {"type": "string"}, "kind": {"type": "string"}, "repo": {"type": "string"}, "head_branch": {"type": "string"}, "submitter_urn": {"type": "string"}}}
   - next: 6
   - on_failure: fail

8. **Record the decision** - Write the intake decision to MNEMOS so the next
   request reads what was decided instead of reconstructing it from logs.
   Terminal.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "hive-intake", "tags": ["sop", "hive-intake"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail