# Outward-send approval

Decide, from the recorded gate results alone, whether a prepared action goes
out, is held, or needs the operator. The decision is the `outward_send.decide`
capability: a pure function of the request, so the same gates always take the
same branch. `llm.generate` appears once, as the draft step for `email` and
`lkml_reply`; it drafts the text and nothing else. Every gate in step 2 measures
the text this step produced, so a draft that smuggles in a marker, a payload, or
an oversized body is caught deterministically.

Input (the trigger payload): the recorded request — `kind`, `target`, `text`,
`plain_text`, `secret_gate`, `attribution_scan`, `soak`, `rate`, `approved`,
`t2_or_upstream_kernel`.

Every step must return the WHOLE request, not just its own field: the engine
pipes one step's output to the next, and step 2 reads the accumulated request
from exactly that payload. Step 1 returns the request with `text` and
`plain_text` set from what it drafted.

Routing note: a `switch` bullet takes every port on ONE line, separated by `;`,
and the first matching port wins. An unmatched switch completes the run, so the
last port here is an explicit catch-all into step 7; step 7 then fails closed
(no `content` to record) rather than writing a decision nobody routed.

## Steps

1. **Prepare the outward text** - For `email` and `lkml_reply`, draft the
   message in plain text. For every other kind, return the recorded `text`
   byte-for-byte and do not alter it. Set `plain_text` to true only if what you
   returned really is plain text with no markup or embedded payload.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Prepare the outward text. If kind is email or lkml_reply, draft a short plain-text message under 4000 bytes from the brief. Otherwise return the recorded text exactly as given, unchanged. Never add attribution trailers, links to sessions, or markup.", "system": "You prepare text for a human to read and approve. You never approve, never clear a gate, never send anything, never change the decision, never re-decide and never dispatch. Every gate downstream re-measures whatever you return.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 2
   - on_failure: fail

2. **Decide the send** - Evaluate the policy over the recorded request. An
   unrecognised `kind` and an unadjudicated secret-gate finding both route to
   the operator; everything else routes to `send`, `hold` or `approve`.
   - kind: capability
   - capability: outward_send.decide
   - with: {}
   - input: {"type": "object", "required": ["kind"], "properties": {"kind": {"type": "string"}, "target": {"type": "string"}, "text": {"type": "string"}, "plain_text": {"type": "boolean"}, "approved": {"type": "boolean"}, "t2_or_upstream_kernel": {"type": "boolean"}}}
   - output: {"type": "object", "required": ["decision"], "properties": {"decision": {"type": "string"}, "reason": {"type": "string"}}}
   - switch: ask_operator>$.steps.2.decision == "ask_operator">3; hold>$.steps.2.decision == "hold">4; send>$.steps.2.decision == "send">5; unroutable>>7

3. **Operator adjudication** - A secret-gate finding, or an action kind the
   approval table has no gates for. The operator either records the finding as
   a false positive or refuses the send. Only `secret_gate` is editable here:
   every other gate result is evidence, not a preference.
   - kind: checkpoint
   - policy: outward-send
   - prompt: Outward send needs your decision. {{steps.2.reason}} Record the finding as a false positive only if you checked it.
   - edit: secret_gate
   - next: 5
   - on_failure: fail

4. **Operator approval to send** - The gates are satisfied but no operator has
   approved the send. Every kind needs this step; `email` and `lkml_reply` are
   draft-only until it clears.
   - kind: checkpoint
   - policy: outward-send
   - prompt: Approve this outward send? {{steps.2.reason}}
   - edit: approved
   - next: 5
   - on_failure: fail

5. **Send** - Gates satisfied and an operator approved. Perform the send through
   the configured transport, with exactly the text step 1 returned and to
   exactly the target in the request. Nothing here may alter either.
   - tools: shell, http_request
   - next: 6
   - on_failure: fail

6. **Summarise for the operator** - Write the operator-facing summary of what
   was sent or held and which gate decided it. Summarise only; the decision is
   already made.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this outward-send decision for the operator: the decision, the gate that produced it, and the target. Do not re-decide.", "system": "You report a decision that has already been made. Never change it, never re-decide, never approve, never clear a gate, never dispatch and never send anything.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 7
   - on_failure: goto:7

7. **Record the decision** - Write the decision to MNEMOS so the next run reads
   what was decided instead of reconstructing it from logs. Terminal.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "outward-send", "tags": ["sop", "outward-send"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail