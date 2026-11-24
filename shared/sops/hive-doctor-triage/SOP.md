# Hive doctor triage

Manual decision workflow over a recorded `facts` envelope. The decision is pure:
protected lanes and loops escalate; known signatures take fixed actions;
unschedulable jobs escalate; transient failures retry within budget. A model may
suggest a release at confidence 0.7–1.0 or supply diagnosis text, never privileged
work. Purges, restarts and delegated fixes always require an operator checkpoint.
Payload `approved` and `standing_auto_approve` fields are historical data only.

The Python executor reads a versioned JSON description and rechecks its own
safety rails. Its scoped approval store is separate from the SOP broker: an
operator must record the exact executor digest after reviewing the request.
Checkpoint approval alone does not create that grant. Every decision includes
exact JSON audit content; the model writes only a separate summary.

Nothing is deployed or scheduled. The trigger is manual; see the migration
requirements in docs/sop/hive-adapters-and-review-escalation.md §8.

## Steps

1. **Decide the triage** - Read the measured facts and emit a structured decision, executor envelope and exact audit content.
   - kind: capability
   - capability: hive_doctor_triage.decide
   - with: {}
   - input: {"type": "object", "required": ["facts"], "properties": {"facts": {"type": "object", "required": ["base_kind", "signature", "cluster_count", "loop_count", "loop_window_secs", "retry_budget", "lane", "hosts", "submitter_urn", "head_branch"], "properties": {"base_kind": {"type": "string"}, "cluster_count": {"type": "integer"}, "signature": {"type": "object"}, "loop_count": {"type": "integer"}, "loop_window_secs": {"type": "number"}, "retry_budget": {"type": "object"}, "lane": {"type": "object"}, "hosts": {"type": "object"}, "job_id": {"type": "string"}, "submitter_urn": {"type": "string"}, "head_branch": {"type": "string"}, "llm": {"type": "object"}, "approved": {"type": "boolean"}, "standing_auto_approve": {"type": "boolean"}}}}}
   - output: {"type": "object", "required": ["decision", "rule", "requires_approval", "destructive", "needs_dispatch", "llm_action_used"], "properties": {"decision": {"type": "string", "enum": ["act", "no_action", "escalate"]}, "rule": {"type": "string"}, "action": {"type": "object"}, "description": {"type": "string"}, "submitter_urn": {"type": "string"}, "head_branch": {"type": "string"}, "requires_approval": {"type": "boolean"}, "destructive": {"type": "boolean"}, "needs_dispatch": {"type": "boolean"}, "approved": {"type": "boolean"}, "diagnosis": {"type": "string"}, "llm_action_used": {"type": "boolean"}, "reason": {"type": "string"}}}
   - switch: destructive>$.steps.1.requires_approval == "true">3; dispatch>$.steps.1.needs_dispatch == "true">3; escalate>$.steps.1.decision == "escalate">2; quiet>$.steps.1.decision == "no_action">5; unroutable>>2

2. **Review the held decision** - Show the rule, reason and diagnosis for escalation or no-action outcomes. No executor work is dispatched.
   - kind: checkpoint
   - policy: hive-doctor-escalation
   - prompt: Review the doctor's held decision. Decision: {{steps.1.decision}}. Rule: {{steps.1.rule}}. Reason: {{steps.1.reason}}. Diagnosis: {{steps.1.diagnosis}}. Nothing was executed.
   - next: 5
   - on_failure: fail

3. **Operator approval for executor dispatch** - Review the exact action for every dispatch, including non-destructive work. The broker records the authenticated operator identity, decision, run, step and time. Timeout at 15 minutes cancels the run. After approval the operator must invoke `python -m hive.workers.doctor_grants issue --action <exact-action-json> --approver operator:<identity>` against the chosen state file and compare the printed digest with the action; the executor spends that grant once. The checkpoint itself cannot create a blanket grant.
   - kind: checkpoint
   - policy: hive-doctor-destructive
   - prompt: Approve this doctor executor dispatch? Rule: {{steps.1.rule}}. Action: {{steps.1.action}}. Approve only this action. If destructive, issue a separate scoped grant for exactly this action; do not raise the job cap, do not add a host, and do not purge a job outside the action above.
   - edit: approved
   - next: 4
   - on_failure: fail

4. **Dispatch the executor job** - Route the versioned JSON description only to the doctor worker. It executes the recorded action without another model call and rechecks local safety and approval state.
   - kind: capability
   - capability: hive.job_create
   - with: {"kind": "doctor:execute", "project": "hive", "repo": "zeroclaw-labs/graeae-hive", "eligible_kinds": ["doctor"]}
   - input: {"type": "object", "properties": {"decision": {"type": "string"}, "rule": {"type": "string"}, "action": {"type": "object"}, "description": {"type": "string"}, "submitter_urn": {"type": "string"}, "head_branch": {"type": "string"}, "requires_approval": {"type": "boolean"}, "destructive": {"type": "boolean"}, "needs_dispatch": {"type": "boolean"}, "diagnosis": {"type": "string"}, "llm_action_used": {"type": "boolean"}, "reason": {"type": "string"}}}
   - output: {"type": "object", "required": ["job_id", "kind"], "properties": {"job_id": {"type": "string"}, "kind": {"type": "string"}, "repo": {"type": "string"}, "head_branch": {"type": "string"}, "submitter_urn": {"type": "string"}}}
   - next: 5
   - on_failure: fail

5. **Summarise the decision** - Generate optional display text in summary. Echo the original content unchanged so the model cannot rewrite the audit.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this doctor triage decision for the operator: the failure signature, the decision, the rule that produced it, whether a destructive action waited on approval, and the model's diagnosis if there was one. Do not re-decide and do not recommend different actions.", "system": "You report a decision that has already been made. Never change the decision, never re-decide, never approve, never clear a gate, never dispatch and never send anything.", "output_key": "summary", "echo": ["content"]}
   - output: {"type": "object", "required": ["content", "summary"], "properties": {"content": {"type": "string"}, "summary": {"type": "string"}}}
   - next: 6
   - on_failure: goto:6

6. **Record the decision** - Store the exact facts and decision in MNEMOS. Executor cooldowns and approvals live in the separate local file store; this audit is not their source.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "hive-doctor-triage", "tags": ["sop", "hive-doctor-triage"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail
