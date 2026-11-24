# Review escalation

Decide, from the recorded review history alone, whether the change is approved,
needs one more round on the current rung, needs the next rung, or needs a human.
The decision is the `review.decide` capability: a pure function, so the same
history always takes the same branch. `llm.generate` appears once, as a summary
for humans; it cannot decide, approve, escalate or dispatch.

Input (the trigger payload, and the output of every round step): the review
rounds so far, each `{rung, requested, reviewers[{model, family, verdict,
findings[{severity, title, disposition}]}]}`, plus `deepseek_peak`.

Every round step must return the WHOLE history, not just its own round: the
engine pipes one step's output to the next, and step 1 reads the accumulated
rounds from exactly that payload.

Routing note: a `switch` bullet takes every port on ONE line, separated by `;`,
and the first matching port wins. An unmatched switch completes the run, so the
last port here is an explicit catch-all into step 8; step 8 then fails closed
(no `content` to record) rather than writing a decision nobody routed.

## Steps

1. **Decide the escalation** - Evaluate the policy over the accumulated history.
   `requires_gate` is true only for an escalation that reaches Codex, and it is
   the port that forces the operator gate.
   - kind: capability
   - capability: review.decide
   - with: {"deepseek_peak": false}
   - input: {"type": "object", "required": ["rounds"], "properties": {"rounds": {"type": "array"}, "deepseek_peak": {"type": "boolean"}}}
   - output: {"type": "object", "required": ["decision"], "properties": {"decision": {"type": "string"}, "rung": {"type": "string"}, "requires_gate": {"type": "boolean"}, "panel": {"type": "array", "items": {"type": "string"}}, "reason": {"type": "string"}}}
   - switch: escalate_to_codex>$.steps.1.requires_gate == "true">3; escalate>$.steps.1.decision == "escalate">4; ask_operator>$.steps.1.decision == "ask_operator">6; approve>$.steps.1.decision == "approve">7; next_round>$.steps.1.decision == "next_round">2; unroutable>>8

2. **Run another round on this rung** - Dispatch the panel the policy chose
   (`$.steps.1.panel`) against the current head, verify every finding against the
   source, and return the whole review history including this round.
   - tools: shell, http_request
   - next: 1
   - on_failure: fail

3. **Operator gate before Codex** - Codex is the last rung and the most expensive
   one. Nothing reaches `gpt-6-sol` without a human clearing this gate.
   - kind: checkpoint
   - policy: codex-escalation
   - prompt: Escalating the review to Codex. {{steps.1.reason}} Approve only when the rungs below have already failed twice.
   - next: 5
   - on_failure: fail

4. **Run a round on the escalated rung** - Dispatch the panel for the rung the
   policy escalated to, verify every finding against the source, and return the
   whole review history including this round.
   - tools: shell, http_request
   - next: 1
   - on_failure: fail

5. **Run the Codex round** - Dispatch `gpt-6-sol` against the current head,
   verify every finding against the source, and return the whole review history
   including this round.
   - tools: shell, http_request
   - next: 1
   - on_failure: fail

6. **Hand the decision to the operator** - The ladder cannot advance on its own.
   Surface the reason and what the next rung would need.
   - kind: checkpoint
   - prompt: Review escalation stopped and needs you: the ladder is exhausted or the last round was not decidable.
   - next: 7
   - on_failure: fail

7. **Summarise the decision** - Write the operator-facing summary of what the
   policy decided and why. Summarise only; the decision is already made.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this review-escalation decision for the operator: the decision, the rung it reached, the review rounds behind it, and the findings still open. Do not re-decide and do not recommend a different outcome.", "system": "You report a decision that has already been made. Never change it.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 8
   - on_failure: goto:8

8. **Record the decision** - Write the decision to MNEMOS so the next run reads
   the history instead of reconstructing it from logs.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "review-escalation", "tags": ["sop", "review-escalation"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail