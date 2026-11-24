# Fleet hygiene response

Decide, from the recorded host report alone, what a hygiene sweep must do about
disk, tmpfs, leaked processes and a stale zoder pin. The decision is the
`fleet_hygiene.decide` capability: a pure function, so the same report always
yields the same ordered action list. `llm.generate` appears once, as the
summariser; it cannot dispatch a reaper, reap a PID, or change a severity.

Input (the trigger payload): the host report ITSELF — `host`,
`disk_used_fraction` (a fraction of 1.0, not a percentage),
`tmpfs_build_mounts`, `leaked[{pid, workspace, workspace_deleted, job_finished,
job_live, shared_daemon}]`, `zoder{pin_present, pinned_sha, package_sha,
nightly_failed_days}`, and `standing_scratch_reaper_policy`. There is no
`report` wrapper: at step 1 the engine hands this decision the trigger event
verbatim, so the report is the payload. (`hive-intake` and
`riskyeats-editorial` DO wrap theirs — `{"job": ...}`, `{"item": ...}` — because
they have a second field beside the record.)

Every step must return the WHOLE report, not just its own field: the engine pipes
one step's output to the next, and step 1 reads the accumulated report from
exactly that payload.

The policy this SOP encodes, in the order step 1 evaluates it: disk over 70%
reaps scratch to 3 days with a dry run first; over 85% additionally blocks new
builds and alerts; tmpfs used for builds is flagged, not reaped; leaked
processes in a deleted or finished workspace are reaped by EXACT PID only, never
a pattern, and never a live job's process or the shared zeroclaw daemon; a
package behind its pin keeps the pin, with an alert when the nightly has been
failing more than 2 days.

Routing note: a `switch` bullet takes every port on ONE line, separated by `;`,
and the first matching port wins. An unmatched switch completes the run, so the
last port here is an explicit catch-all into step 5; step 5 then fails closed
(no `content` to record) rather than writing a decision nobody routed. Every other
port is guarded, because a guard-less port above the catch-all shadows it and makes
an unroutable decision look like a quiet one — `clean` therefore reads
`requires_operator == "false"` rather than matching everything the earlier ports
missed.

## Steps

1. **Decide the response** - Evaluate the policy over the recorded report. The
   output carries the action list, `requires_approval` (a destructive action the
   standing scratch-reaper policy does not already cover), `requires_operator`,
   and `protected_pids` — the PIDs the policy deliberately left alone, so the
   record shows the protected set and not only the acted-on one.
   - kind: capability
   - capability: fleet_hygiene.decide
   - with: {}
   - input: {"type": "object", "required": ["host"], "properties": {"host": {"type": "string"}, "disk_used_fraction": {"type": "number"}, "standing_scratch_reaper_policy": {"type": "boolean"}}}
   - output: {"type": "object", "required": ["host", "actions"], "properties": {"host": {"type": "string"}, "actions": {"type": "array", "items": {"type": "object"}}, "requires_approval": {"type": "boolean"}, "needs_dispatch": {"type": "boolean"}, "requires_operator": {"type": "boolean"}, "protected_pids": {"type": "array", "items": {"type": "integer"}}}}
   - switch: destructive>$.steps.1.requires_approval == "true">3; dispatch>$.steps.1.needs_dispatch == "true">4; act>$.steps.1.requires_operator == "true">2; clean>$.steps.1.requires_operator == "false">5; unroutable>>5

2. **Act on the non-destructive actions** - Record the flags and pin decisions:
   no new builds on this host, tmpfs used for builds, the zoder pin kept. These
   destroy nothing, so they do not wait on an approval. Do NOT dispatch the
   reaper or the reap job from here.
   - tools: shell, http_request
   - next: 5
   - on_failure: fail

3. **Operator approval for the destructive actions** - A reaper sweep or an
   exact-PID reap is about to destroy files and processes. The prompt names the
   exact PIDs; nothing here may widen them, turn them into a pattern, or add a
   PID the report did not list. When the operator's standing scratch-reaper
   policy already covers the host, step 1 sets `requires_approval` false and the
   `destructive` port does not match, so this step is never reached for it.
   - kind: checkpoint
   - policy: fleet-hygiene-destructive
   - prompt: Destructive hygiene actions for {{steps.1.host}}: {{steps.1.actions}}. The PIDs deliberately left alone are {{steps.1.protected_pids}}. Approve only these PIDs.
   - next: 4
   - on_failure: fail

4. **Dispatch the hygiene jobs** - One `hive.job_create` for the reaper sweep
   (dry run first, then the real sweep at the retention step 1 named) and one for
   the exact-PID reap. Both name PIDs, never a pattern, and neither touches a
   live job's process or the shared zeroclaw daemon. This step is reached both
   after an approval and directly when the standing policy already covers the
   host, because covering the approval removes the WAIT, not the WORK.
   - kind: capability
   - capability: hive.job_create
   - with: {"kind": "hygiene", "project": "fleet", "repo": "zeroclaw-labs/zeroclaw"}
   - output: {"type": "object", "required": ["job_id", "kind"], "properties": {"job_id": {"type": "string"}, "kind": {"type": "string"}, "repo": {"type": "string"}, "head_branch": {"type": "string"}, "submitter_urn": {"type": "string"}}}
   - next: 5
   - on_failure: fail

5. **Summarise the actions** - Write the operator-facing summary: the ordered
   action list, which actions waited on approval, and which PIDs were protected.
   Summarise only; the decision is already made.
   - kind: capability
   - capability: llm.generate
   - with: {"instruction": "Summarise this fleet-hygiene decision for the operator: the host, the ordered actions, which waited on approval, and which PIDs the policy protected. Do not re-decide and do not recommend different actions.", "system": "You report a decision that has already been made. Never change it, never re-decide, never approve, never clear a gate, never dispatch and never send anything.", "output_key": "content"}
   - output: {"type": "object", "required": ["content"], "properties": {"content": {"type": "string"}}}
   - next: 6
   - on_failure: goto:6

6. **Record the actions** - Write the ordered action list and the protected PID
   set to MNEMOS so the next sweep reads what was done rather than
   reconstructing it from logs. Terminal.
   - kind: capability
   - capability: mnemos.store
   - with: {"category": "decisions", "subcategory": "fleet-hygiene", "tags": ["sop", "fleet-hygiene"]}
   - output: {"type": "object", "required": ["memory_id"], "properties": {"memory_id": {"type": "string"}, "category": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}
   - terminal: true
   - on_failure: fail