# RiskyEats editorial policy

Decide, from the recorded evidence alone, what a candidate item may say when it
is published. The decision is the `riskyeats_editorial.decide` capability: a
pure function of the evidence rows, so the same evidence always takes the same
branch. `llm.generate` appears once, as the summariser; it cannot publish,
demote, hold or approve.

**This SOP decides and records. It does not replace the pipeline's code-level
guards.** Those stay exactly where they are — the ones that stop a bad row
reaching the database are not moved, weakened or duplicated here. This SOP is
the layer above them: it reads the evidence a candidate was built from, decides
whether the item may be published as worded, and records the decision. It never
writes production data, and a production-data change or ledger supersession it
clears still goes through the operator's `approval` step with the pipeline
running unchanged behind it.

Input (the trigger payload): the recorded item — `kind` (`closure`, `opening`,
`near_miss_share_card`, `alert`), `venue`, `evidence[{venue, official,
news_article, permanence_claim, reopened, index}]`, `roundup{says_reopened,
venues}`, `card{header_metro, header_county, venues[{name, severity, town}],
window_days}`, `changes_production_data`, `ledger_supersession`,
`operator_approved`.

The policy this SOP encodes, in the order step 1 evaluates it: an
emergency-order/inspection roundup that says a venue reopened never yields a
permanent closure for any venue it names, unless that venue has its OWN adjacent
permanence claim (article-wide fail-safe, operator 2026-10-22); a share card
names at most 25 venues over 30 days, worst severity first, with metro + county
in the header and each venue's town; a production-data change or ledger
supersession requires operator approval; and a lone uncorroborated news article
never confirms a closure — it is demoted to an alert, not dropped.

Routing note: a `switch` bullet takes every port on ONE line, separated by `;`,
and the first matching port wins. An unmatched switch completes the run, so the
last port here is an explicit catch-all into step 6; step 6 then fails closed
(no `content` to record) rather than writing a decision nobody routed.

## Steps

1. **Decide the item** - Evaluate the policy over the recorded evidence. The
   fail-safe and the share-card shape are hard blocks; the lone-article rule is a
   demotion; the approval gate precedes the demotion so an unapproved data change
   is never demoted into something that would still need an approval.
   `publish` and `publish_closure` are two ports on the same target because the
   condition language has no OR: there is no way to write "publish OR
   publish_closure" in one guard.
   - kind: capability
   - capability: riskyeats_editorial.decide
   - with: {}
   - input: {"type": "object", "required": ["item"], "properties": {"item": {"description": "the recorded candidate item"}}}
   - output: {"type": "object", "required": ["decision"], "properties": {"decision": {"type": "string"}, "reason": {"type": "string"}, "publish_as": {"type": "string"}, "may_publish": {"type": "boolean"}}}
   - switch: hold>$.steps.1.decision == "hold">2; demote>$.steps.1.decision == "demote">3; ask_operator>$.steps.1.decision == "ask_operator">4; publish_closure>$.steps.1.decision == "publish_closure">5; publish>$.steps.1.decision == "publish">5; unroutable>>6

2. **Held** - The article-wide fail-safe or a share-card shape rule blocked this
   item. Read the reason. Nothing is published from this path: a closure cannot
   come out of a roundup that says the venue reopened, and a card that names 26
   venues is not a card this policy publishes.
   - kind: checkpoint
   - prompt: Item held by the editorial policy: {{steps.1.reason}}
   - next: 6
   - on_failure: fail

3. **Publish the demoted item** - A lone uncorroborated news article never confirms a closure. Publish it as {{steps.1.publish_as}} instead: the item still goes out, it just does not assert a closure. Do NOT publish it as a closure, and do NOT add a corroboration claim that is not in the evidence.
   - tools: shell, http_request
   - next: 6
   - on_failure: fail

4. **Operator approval** - A production-data change or a ledger supersession
   needs the operator. `may_publish` says whether clearing this gate publishes
   the item or leaves a demotion standing. The pipeline's own guards run behind
   this step, unchanged; this approval does not disable any of them.
   - kind: checkpoint
   - policy: riskyeats-editorial
   - prompt: {{steps.1.reason}} Approving does not disable any pipeline guard.
   - edit: operator_approved
   - next: 5
   - on_failure: fail

5. **Publish** - The policy cleared the item for the wording it has. Publish it through the pipeline, which applies its own code-level guards as it always did. Do not add a claim the evidence does not carry, and do not bypass or relax any of those guards.
   - tools: shell, http_request
   - next: 6
   - on_failure: fail

6. **Summarise the decision** - Write the operator-facing summary: the decision,
   the rule that produced it, and the evidence behind it. Summarise only; the
   decision is already made.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this editorial decision for the operator: the decision, the policy rule that produced it, and the evidence rows behind it. Do not re-decide and do not recommend a different outcome.", "system": "You report a decision that has already been made. Never change it, never re-decide, never approve, never clear a gate, never dispatch and never send anything.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 7
   - on_failure: goto:7

7. **Record the decision** - Write the decision and the evidence rows it was
   taken from to MNEMOS so the next item reads what was decided rather than
   reconstructing it from logs. Terminal.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "riskyeats-editorial", "tags": ["sop", "riskyeats-editorial"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail