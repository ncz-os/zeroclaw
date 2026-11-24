# Merge-train

Manual decision workflow over a measured `record`. Failed measurements escalate;
only clean fast-forward candidates target GIT-HOST. Every other destination needs
an outward request and operator review. Payload flags authorize no external write.

Every checkpoint requires an authenticated ops-group principal; the durable gate ledger records identity, decision, run, step and time. A 15-minute timeout cancels the run. This SOP has no agent shell. Its fast-forward path is an operator checkpoint;
the checked Python executor is invoked separately and verifies all push URLs,
ancestry and force/mirror settings. Outward records are review artifacts, not
an automatic trigger or a complete `outward-send` request. The operator must
construct and submit that request through the outward SOP's own approval gates.

The decision's exact JSON audit content survives checkpoints, recording and
summarization. Generated summary text never replaces the decision.
Nothing is deployed or scheduled. The trigger remains manual.

## Steps

1. **Decide the branch** - Evaluate the measured record and retain facts, failures and the exact decision in content.
   - kind: capability
   - capability: merge_train.decide
   - with: {}
   - input: {"type": "object", "required": ["record"], "properties": {"repo": {"type": "string"}, "last_run_ago_secs": {"type": "number"}, "min_interval_secs": {"type": "number"}, "opt_in_outward_requests": {"type": "boolean"}, "opt_in_public_forge": {"type": "boolean", "description": "accepted alias of opt_in_outward_requests"}, "on_push_event": {"type": "boolean"}, "record": {"type": "object", "required": ["repo", "branch", "bucket", "target"], "properties": {"repo": {"type": "string"}, "branch": {"type": "string"}, "bucket": {"type": "string"}, "target": {"type": "string"}, "sha": {"type": "string"}, "opens_mr": {"type": "boolean"}, "ahead": {"type": "integer"}, "behind": {"type": "integer"}, "clobbered": {"type": "integer"}, "failures": {"type": "array", "items": {"type": "string"}}}}}}
   - output: {"type": "object", "required": ["decision", "repo", "branch", "bucket", "recorded_failures", "needs_dispatch", "needs_outward_send"], "properties": {"decision": {"type": "object", "properties": {"decision": {"type": "string", "enum": ["fast_forward", "defer", "no_action", "hold", "route_outward", "escalate"]}, "sha": {"type": "string"}, "target": {"type": "string"}, "kind": {"type": "string"}, "reason": {"type": "string"}, "until_secs": {"type": "number"}}, "description": "the tagged decision, with the sha and target the write step reads"}, "repo": {"type": "string"}, "branch": {"type": "string"}, "bucket": {"type": "string"}, "recorded_failures": {"type": "array", "items": {"type": "string"}}, "needs_dispatch": {"type": "boolean"}, "needs_outward_send": {"type": "boolean"}}}
   - switch: outward>$.steps.1.decision.decision == "route_outward">3; fast_forward>$.steps.1.decision.decision == "fast_forward">4; escalate>$.steps.1.decision.decision == "escalate">2; defer>$.steps.1.decision.decision == "defer">6; no_action>$.steps.1.decision.decision == "no_action">6; hold>$.steps.1.decision.decision == "hold">6; unroutable>>2

2. **Review the held cycle** - Present escalation, defer, no-action and hold outcomes under the independent review policy before recording. Nothing is written.
   - kind: checkpoint
   - policy: merge-train-escalation
   - prompt: Review merge-train {{steps.1.repo}}/{{steps.1.branch}} ({{steps.1.bucket}}). Decision: {{steps.1.decision}}. Nothing was written.
   - next: 6
   - on_failure: fail

3. **Review the outward action** - Present the requested action and destination. This checkpoint cannot push or authorize a different target.
   - kind: checkpoint
   - policy: merge-train-outward
   - prompt: Merge-train wants an outward action for {{steps.1.repo}}/{{steps.1.branch}}. Action: {{steps.1.decision}}. Approve only this action and this target; approving it does not authorise any other push, merge request or force-push.
   - next: 5
   - on_failure: fail

4. **Approve the GIT-HOST executor invocation** - Present the measured commit to the operator. This SOP cannot push. Invoke the checked Python executor separately; it verifies ancestry, all push destinations and force/mirror settings before writing GIT-HOST.
   - kind: checkpoint
   - policy: merge-train-execution
   - input: {"type":"object","required":["decision","repo","branch"],"properties":{"decision":{"type":"object","required":["sha","target"],"properties":{"sha":{"type":"string"},"target":{"type":"string"}}}}}
   - prompt: Review {{steps.1.repo}}/{{steps.1.branch}} at {{steps.1.decision.sha}}. This checkpoint records review only; use the checked Python executor for the GIT-HOST fast-forward.
   - next: 6
   - on_failure: fail

5. **Record the outward review** - Save the reviewed decision as an artifact under outward-send. This does not trigger outward execution; the operator must construct a complete request and pass that SOP's own gates.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "outward-send", "tags": ["sop", "merge-train", "outward-send"]}
   - input: {"type": "object", "required": ["decision", "repo", "branch"], "properties": {"decision": {"type": "object", "required": ["decision", "kind", "target"], "properties": {"decision": {"type": "string", "enum": ["route_outward"]}, "kind": {"type": "string", "enum": ["push_public_forge", "pr_open"]}, "target": {"type": "string"}}}, "repo": {"type": "string"}, "branch": {"type": "string"}}, "description": "review artifact; the operator must construct the complete outward-send request separately"}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - next: 6
   - on_failure: fail

6. **Summarise the cycle** - Generate optional display text in summary and echo exact content unchanged.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this merge-train cycle for the operator: each repository, its bucket, the decision, and which repositories failed and why. Do not re-decide and do not recommend different actions.", "system": "You report a decision that has already been made. Never change the decision, never re-decide, never merge, never push, never open a merge request, never dispatch, never approve, never clear a gate and never send anything.", "output_key": "summary", "echo": ["content"]}
   - output: {"type": "object", "required": ["content", "summary"], "properties": {"content": {"type": "string"}, "summary": {"type": "string"}}}
   - next: 7
   - on_failure: goto:7

7. **Record the cycle** - Store exact measured facts, failures and the decision in MNEMOS.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "merge-train", "tags": ["sop", "merge-train"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail
