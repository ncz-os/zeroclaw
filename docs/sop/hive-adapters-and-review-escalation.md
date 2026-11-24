# Hive adapters, review escalation and the decision SOPs (zeroclaw, 2026-10-22)

Operator decision 2026-10-22: SOPs hold **decisions**; deterministic work
(builds, tests, git, coding loops) stays in Hive jobs / zoder / `hive_worker.py`.
A shell command is never routed through a model. Nothing in this work is
deployed: the branches add capabilities, SOP definitions, and tests.

**Phase 1** (`feat/sop-hive-adapters-20261022`) built the three adapters and the
review-escalation pilot: §1–§6. **Phase 2** (`feat/sop-decision-set-20261022`)
adds the four remaining decision SOPs: §7. **Phase 3**
(`feat/doctor-sop-20261022`) adds the doctor pair — `hive_doctor_triage` and
`merge_train` — in §8. Nothing in a later phase replaces anything in an earlier
one; each builds on it.

All line references are against `1db9d92a` (zeroclaw 0.8.5) unless a path is
new in this branch.

## 1. What the engine actually supports (verified, not assumed)

| Question | Answer | Where |
|---|---|---|
| Capability registry | `SopCapabilityRegistry`, a `BTreeMap<String, Arc<dyn SopCapability>>`; `register` overwrites by id, which is how a fail-closed placeholder is replaced by a live adapter | `crates/zeroclaw-runtime/src/sop/capability/registry.rs:13`, `:24` |
| Capability contract | `id()`, `describe()` (deterministic/idempotent/reversible/supports_retry, permissions, input and output JSON schemas), `requires_authored_input()`, `execute()` (sync) | `capability/types.rs:7`, `:52` |
| Step dispatch | `registry.execute_step` merges the step's authored `with` under the trusted plane and the piped payload under `input`, validates input, executes, then validates the **capability's** output schema on success | `capability/registry.rs:72`, `:86-102` |
| Where the engine runs it | `SopEngine::execute_capability_step` on the deterministic path; a deterministic run returns `SopRunAction::DeterministicStep` so a driver can drop the lock between steps | `sop/engine.rs:5004`, `:5030`, `:5352` |
| Step outputs | Stored twice: as a JSON string on `SopStepResult.output` and as a typed value; piping is single-hop (`step_input_value` = the last completed step's output, or the trigger payload at step 1) | `sop/engine.rs:5075`, `:6643` |
| Step schemas | `- input:` / `- output:` are enforced at `step_schema_enforce` (default true); a failure rewrites the recorded output to the failure text and applies `on_failure` | `sop/engine.rs:2363`, `:2377`, `:5109` |
| Schema subset | `type`, `required`, `properties`, `items` only — no `enum`, `minimum`, `pattern`, `oneOf` | `sop/schema/compile.rs:15` |
| Approval gates | `kind: checkpoint` parks a deterministic run (`PausedCheckpoint`) and returns `CheckpointWait`; `SopEngine::resolve_via_broker` is the single chokepoint, `ApprovalBroker::resolve` adds policy membership + quorum, `resume_checkpoint_inner` continues | `sop/engine.rs:5380`, `:514`, `approval/broker.rs:428`, `approval/resolve.rs:33`, `sop/engine.rs:3520` |
| Routing | `route::resolve_next`: `when:` guard (six operators, `$.steps.N.field` paths), then `switch:` ports top-to-bottom, first match wins, no match completes the run | `sop/route/mod.rs:50`, `:77`, `sop/condition.rs:3` |
| LLM executor | A headless driver runs one fresh agent turn per `execute` step (`crate::agent::run`), with the SOP control tools removed from the step turn; the agent's `sop_execute` / `sop_advance` tools are the live-turn equivalents | `sop/executor.rs:1031`, `:180`, `tools/sop_execute.rs:11`, `tools/sop_advance.rs:163` |
| Non-object model output | A model step whose text is not JSON degrades to `Value::String` unless a declared schema recovers a single embedded container; a second candidate is refused as ambiguous | `sop/rundata.rs:85`, `:120` |

Confirmed on 0.8.5: `shell.exec`, `git.status`, `git.diff`, `notify.channel` and
`approval.wait` are fail-closed placeholders that always report a failure
(`capability/builtins.rs:176`, `:210`, `:229`, `:106`), and only `forge.comment`
and `llm.generate` have adapters (`builtins.rs:24-25`).

## 2. Where SOP is the right layer, and where it is not

**SOP (decision layer).** A decision is a rule someone can read, dispute and
change without a prompt: who approves, when to escalate, what may go outward.

- **Review escalation** (the pilot, §4) — approve / another round / escalate /
  ask operator, from the recorded review history.
- **Outward-send approval** — what may leave the fleet, and who signs for it.
  `forge.comment` is already the write-back primitive for exactly this shape.
- **Hive job intake** — which work becomes a job, with which `eligible_hosts` /
  `preferred_models`, under which cap. The decision is a gate; the work is the
  job (§3).
- **Fleet hygiene responses** — a failed/partial artifact or an unclean
  worktree triggers a named response, deterministically.
- **Editorial policy** — what may be published, in what form, after which check.

**Not SOP.** Work whose correctness is "did it build / did the tests pass /
does the code change". That belongs in `hive_worker.py` and zoder, where it is
already deterministic, observable and cheap to re-run. Routing a shell command
through an LLM to get it would add a nondeterministic hop to a deterministic
job and make failures unreproducible.

## 3. The three adapters

All three are registered like `forge.comment` / `llm.generate`: a fail-closed
placeholder in `capability/builtins.rs`, re-registered with a real adapter by
`build_sop_engine_with_capability` (`sop/mod.rs:226-233`), whose daemon wiring
comes from config (`src/main.rs:12858`, `build_sop_store_adapters`). Config is
`[sop.hive] bus_url` / `request_timeout_secs` and `[sop.mnemos] endpoint` /
`request_timeout_secs` (`crates/zeroclaw-config/src/schema.rs:27786`, `:27829`).
No address is compiled in: an unset config leaves the capabilities fail-closed
rather than guessing a fleet host.

### `hive.job_create` (`capability/hive.rs:263`)

`POST <bus>/v1/jobs` with the bus's own `JobCreate` fields
(`submitter_urn`, `kind`, `project`, `repo`, `head_branch`, `base_branch`,
`eligible_kinds`, `eligible_hosts`, `preferred_models`, `description`) and
header `X-Hive-Actor: <submitter_urn>`; returns the job id plus the echoes a
downstream step needs.

The split between planes is the security property: the authored `with` plane
owns the **routing** fields (`kind`, `project`, `repo`, `base_branch`,
`eligible_kinds`, `eligible_hosts`, `preferred_models`) and the piped run payload
may supply only the **per-job** fields (`submitter_urn`, `head_branch`,
`description`). A payload that carries a routing field is rejected, not ignored —
a disagreement between the step's static plane and its event is an authoring bug
the operator must see, not a value to drop. `requires_authored_input()` is
therefore `true`, so a payload-only step fails closed at load-time validation.

`supports_retry` is `false` on purpose: a retried create is a second job. The
adapter uses `bridge::run_bridged_to_completion`, so a slow bus makes the step
wait for the real answer instead of failing while the job it created keeps
running.

### `hive.job_status` (`capability/hive.rs:357`)

`GET <bus>/v1/jobs?limit=N` (1..=1000, default 100) and select the id. The bus
also serves `GET /v1/jobs/{id}`, but the list route is the one every other client
uses, so a capability built on it cannot drift onto a route nobody exercises.
Reports `status` plus the completion evidence the bus's own completion gate
reads: `head_sha`, `remote_verified`, `commits`, `exit_code`, `worktree_clean`
(read from `result`, falling back to the row's top level for older lineages).
A job id outside the window is a failure, never a default status.

### `mnemos.store` (`capability/mnemos.rs:127`)

`POST <endpoint>/v1/memories` with `content`, `category`, `subcategory` and tags;
returns the memory id. Tags ride under `metadata.tags` because MNEMOS's current
`MemoryCreateRequest` has no first-class `tags` field and silently drops unknown
keys. No credential is configured or sent: the only header is `Content-Type`,
so there is no secret that can reach a step output or a log line.

All three: non-2xx, an unreadable body, a body missing the documented id, and a
timeout are failures, never synthesized values. Tests run against local mock
HTTP servers (`tests/fixtures`-style loopback axum servers on ephemeral ports);
no test contacts the real bus or MNEMOS.

## 4. Pilot SOP: review escalation

`shared/sops/review-escalation/{SOP.toml,SOP.md}` — loaded in the test by the
engine's own loader, so a `SOP.md` syntax error fails the build.

The decision is the `review.decide` capability (`capability/review_decide.rs:493`):
a pure function of the recorded review history — no clock, no I/O, no model.
Encoded exactly as the operator stated it:

1. A failed, empty, truncated or partial round is never an approval
   (`ReviewRound::is_complete`).
2. Approval needs structured `approve` verdicts from **two families in the same
   complete round**, with no open blocking finding in it — or one Codex
   (`gpt-6-sol`) approve once Codex was reached by escalation. Two models of one
   family are one family; an approve from an earlier round does not carry
   forward.
3. The ladder is local (`qwen38` + `gemma4-31b`) → `MiniMax-M3.1-Flash-Preview`
   (+ `deepseek-flash` off-peak) → `MiniMax-M3` → `gpt-6-sol`.
4. Three consecutive **complete** rounds that each raise a new blocking finding,
   while each of the two preceding rounds had all of its blocking findings
   disproved or fixed, escalates one rung; so does a rung returning two failed /
   unparseable rounds. `deferred` does not count as resolved.
5. The output is `approve` | `next_round {panel}` | `escalate {rung}` |
   `ask_operator {reason}`. At the top of the ladder the function returns
   `ask_operator` with the reason instead of looping.

Two encoding choices worth naming:

- **`requires_gate` is an output, not routing prose.** An `escalate` decision
  carries `requires_gate: true` exactly when the target rung is Codex, and the
  SOP's first switch port (`$.steps.1.requires_gate == "true"`) targets the
  `kind: checkpoint` step that names an approval policy. An authoring surface
  that reorders ports cannot dispatch Codex without the gate, and the condition
  language (`when:`/`switch:` guards) cannot express "escalate AND codex".
- **The model may only summarise.** `llm.generate` appears once (step 7), on the
  already-decided path, writing `content` for the operator. It cannot decide,
  approve, escalate or dispatch; its output feeds `mnemos.store` (step 8), which
  is `terminal: true`.

## 5. July HOST-I trial failure modes, and how this design avoids each

| Failure | How this design avoids it |
|---|---|
| `model_switch` self-kill — the run switched the model that was executing it and died mid-step | The decision layer never switches models. Rung changes are data (`Rung`), and a rung's panel is returned by a pure function. The model that summarises cannot be selected by the run it summarises. |
| Non-object JSON step outputs — a step returned text, and the next step's binding silently read nothing | Every capability declares an `output_schema` that requires an object (`registry.rs:105`, and the step's own `output:` contract at `engine.rs:2377`). `llm.generate` fails closed when an `echo` field is absent rather than emitting a partial object. The pilot's step 1 and step 8 both declare required keys, so an unparseable decision fails the step instead of routing somewhere arbitrary. |
| The output schema was not passed to the model | The engine cannot ask a model for a shape it does not validate; the only model step is a summary whose shape the SOP declares, and the decision it reports is computed before the model runs. Validation of the model's own output happens on the capability's schema (`registry.rs:105-110`). |
| Cleanup skipped — the trial left state behind | `hive.job_create` and `mnemos.store` wait for the server's real answer past the timeout instead of reporting failure while the write continues in the background (`bridge::run_bridged_to_completion`), so a retry cannot double-submit and the run's recorded history matches the fleet. There is no temporary worker, workspace or session to clean up: the pilot's only side effects are a bus job and a memory, both recorded in the run store and returned as ids. |

## 6. Replay result (2026-10-22 histories)

`crates/zeroclaw-runtime/tests/sop_review_escalation_replay.rs` +
`tests/fixtures/review_replay_{riskyeats,zoder}_20261022.json`.

- **RiskyEats roundup branch** (6 rounds): the policy escalates at round 2 (two
  rounds that each lost a reviewer → local → flash) and again at round 5 (the
  non-convergence round, flash → m3); it never approves a failed/partial round;
  the final Codex approve returns `approve`.
- **zoder integration** (3 rounds): round 1 is three `request_changes` rounds of
  disproved findings → `next_round`; the Codex `request_changes` round (sandbox
  gate) is not an approval and the ladder is exhausted → `ask_operator`; the
  final Codex approve returns `approve`.

Neither recorded history escalates to Codex on the policy's own, because neither
accumulates three complete non-converging rounds — the operator escalated by
hand in both sessions. That is the honest replay outcome and it is why the
escalation rule is a floor (it fires no later than non-convergence), not a
trigger. The Codex rounds in both fixtures come from HOST-A, which refused this
host's SSH key on 2026-10-22; they are recorded from the operator's round summary,
not from the review JSON. See the report for the consequence.
## 7. Phase 2: the four remaining decision SOPs

§2 listed four SOP-shaped decisions that phase 1 did not build. Phase 2 builds
all four, on the pilot's shape: **the decision is a pure function the SOP calls**,
deterministic work runs through the phase-1 adapters, every decision is recorded
by `mnemos.store`, and `llm.generate` may draft or summarise text and nothing
else.

| SOP | Decision capability | Output shapes |
|---|---|---|
| `outward-send` | `outward_send.decide` | `send` \| `hold {reason}` \| `ask_operator` |
| `hive-intake` | `hive_intake.decide` | `accept` \| `repair {missing}` \| `defer {until}` \| `reject {reason}` \| `ask_operator` |
| `fleet-hygiene` | `fleet_hygiene.decide` | an ordered action list + `requires_approval` / `needs_dispatch` / `requires_operator` / `protected_pids` |
| `riskyeats-editorial` | `riskyeats_editorial.decide` | `publish` \| `publish_closure` \| `demote {publish_as}` \| `hold {reason}` \| `ask_operator` |

All four are registered in `capability/builtins.rs` next to `review.decide`:
pure functions, so there is no adapter and no fail-closed placeholder — there is
nothing to inject. What they have instead is a schema, so a malformed request is
a step failure the SOP routes rather than a wrong branch.

### 7.1 `outward_send.decide` (`capability/outward_send.rs`)

1. **Every kind requires an operator `approval` step.** No kind auto-sends.
   `email` and `lkml_reply` are *draft-only* until that approval exists, and the
   hold reason says so, so a record of "held" is distinguishable from a record of
   "blocked on a gate". The action set is **closed at nine**
   (`OutwardAction::ALL`): an absent or unrecognised `kind` is
   `ask_operator`, never a send and never a hold — a hold says "blocked for a
   reason you can see", which is false for a kind the table has never heard of.
2. **A public-forge push** requires a clean secret gate **or a recorded
   operator-identified false positive**, and a clean attribution scan. Two
   classes of marker, tested separately because the policy draws them
   separately: `Claude` / `Co-Authored-By` / session links are forbidden on
   every repo; `Assisted-by` + `AI-Scope` are allowed **only** on
   `singularityos-lab`. Anything the scan reports that it did not classify is
   held — the exemption covers exactly the two trailers and nothing else.
3. **T2 / upstream kernel PRs** need `>= 72 h` of soak on **shipped** images.
   Three ways to fail it, each tested: no soak at all, a soak under 72 h, and a
   long soak on unshipped images.
4. **The GitHub rate rule**, both halves: at most 3 PRs per upstream repo per
   24 h, and **never** a PR burst paired with force-pushes. Either half alone is
   fine; only the pair is forbidden, and that is asserted in both directions.
5. **Outward text is short and plain**: `<= 4000` bytes and plain. The boundary
   is tested from both sides.

**The secret gate's fail-closed default is the design point.** `SecretGateResult`
has no `#[default] = Clean`: its `Default` is
`Flagged { false_positive_recorded: false }`, so a request that records no gate
result at all routes to `ask_operator` rather than reading as a clean scan
(`capability_fails_closed_on_a_malformed_request` and
`an_unrecorded_gate_is_never_treated_as_a_passing_gate` pin this).

**The SOP structure.** `llm.generate` is step 1, and it is a **drafter**: for
`email` and `lkml_reply` it writes the message; for every other kind it returns
the recorded text byte-for-byte. Step 2's gates then measure whatever step 1
returned, so a draft that smuggles in a marker, a payload, or an oversized body
is caught deterministically. This is the one place a model precedes a decision in
these four SOPs, and the reason is that the thing being gated is the text. Every
other model step in the set is a post-decision summariser.

### 7.2 `hive_intake.decide` (`capability/hive_intake.rs`)

Precedence is the port order in the SOP's switch, and each precedence choice is
argued in the module: `repair` (missing clauses) → `repair` (`build` without its
eligible kind) → `reject` (RiskyEats, missing base branch) → `defer` (DeepSeek
peak) → `ask_operator` (spend) → `accept`.

1. **Seven required clauses**, each a bool the deterministic checker records.
   A missing clause is `repair` naming **exactly** the missing ones, in the
   policy's order — tested by dropping each one in turn from a fully-satisfied
   record and asserting both the repair content and that restoring it accepts.
2. **`build` jobs need `eligible_kinds = ["zeroclaw"]`.** A `repair`, because it
   is a missing clause in the request, not a rejected project. A `review` job is
   unaffected.
3. **RiskyEats jobs are never eligible on HOST-C and never run the
   pipeline/publish.** Both are `reject`, each naming what was violated, and the
   project tag is matched case-insensitively because humans write it.
4. **DeepSeek-preferring jobs defer during the UTC peak windows** (01:00–04:00,
   06:00–10:00, Mon–Fri). The window is a constant table (`PEAK_WINDOWS`), and
   "now" is an **input** (`UtcNow { weekday, hour }`), not a `SystemTime::now()`
   a test cannot control. Boundaries tested: 01:00 and 03:59 in, 04:00 and 00:59
   out; Friday in, Saturday and Sunday out at 02:00.
5. **A missing `base_branch` is rejected unless the job `depends_on` its
   creator.** A branch that exists needs neither; no base branch at all is not a
   missing one.
6. **Weekly paid spend above 70% of $200 escalates to the operator.** `>`, not
   `>=`: exactly $140.00 accepts, $140.01 escalates. The escalation names the
   spend and the budget in its reason.

**The `accept` output is dispatchable against the real adapter, and that is
pinned from both ends.** `hive.job_create` reads `submitter_urn`, `head_branch`
and `description` from the run payload and **refuses** a payload carrying a
routing field. So `Accept` carries the whole request under `job` for the record
**and** lifts those three per-job fields to the top level, and carries no
routing field. `an_accept_is_directly_dispatchable_and_carries_no_routing_field`
asserts both halves, so neither capability can drift without failing here.

**Known gap, recorded rather than worked around.** `eligible_kinds`,
`eligible_hosts` and `preferred_models` are also routing fields, and the
adapter refuses them from the payload — but the intake policy actually decides
them (a `build` job's `eligible_kinds`, a RiskyEats job's `eligible_hosts`). A
single static `with` cannot carry a per-job value for them, so a job whose
routing differs from this SOP's defaults would dispatch with the defaults.
Nothing is deployed in this phase, so no wrong job can be created. The fix is in
the adapter's plane split (per-job routing allowed from the payload,
`kind`/`project`/`repo` still authored). Asserted in
`per_job_routing_fields_are_authored_today_and_that_is_the_documented_gap`.

### 7.3 `fleet_hygiene.decide` (`capability/fleet_hygiene.rs`)

An **ordered action list**, not a single verdict, because a host can be over 85%
disk, running builds on tmpfs, holding three reaped PIDs and a stale zoder pin
at once, and an operator needs the whole picture before approving anything.

1. **Disk `> 70%`** → `ReapScratch { retention_days: 3, dry_run: true }`. The
   thresholds are strictly greater-than, tested from both sides (70.0% is not
   over 70%; 85.0% reaps but does not block). `> 85%` **additionally** emits
   `AlertOperator { no_new_builds: true }`.
2. **tmpfs used for builds** is `FlagTmpfsBuilds` — a flag, never a reaper.
3. **Leaked processes** are reaped by `ReapExactPids { pids }`. The reapable set
   excludes a **live** job's process and the **shared zeroclaw daemon**, and
   `reapable()` is a separate method from `protected()` so the two sets cannot be
   computed from one another by accident. The protected PIDs are carried in the
   output as `protected_pids`, so the record shows what was deliberately *not*
   done, not only what was. **There is no pattern field in the action at all**:
   `a_reap_names_pids_not_patterns` asserts the serialized action has no
   `pattern` and no `match` key, so the shape itself is the guarantee.
4. **A package behind its pin** keeps the pin. Both halves tested: a matching
   package, no pin, and a nightly that has not produced a package yet are all
   "no action"; different shas is the only mismatch. `> 2` failed nightly days
   adds `NightlyFailing`.
5. **Destructive actions sit behind `approval`** unless the operator's standing
   scratch-reaper policy covers the host — and that policy is an **input**
   (`standing_scratch_reaper_policy`), not an assumption. Covering the approval
   removes the *wait*, not the *work*, which is why the decision emits **two**
   booleans:

   | Output | True when | SOP port |
   |---|---|---|
   | `requires_approval` | a destructive action exists and the standing policy does not cover it | `destructive` → the checkpoint |
   | `needs_dispatch` | a destructive action exists at all | `dispatch` → `hive.job_create` |
   | `requires_operator` | any warn/critical action, or an approval is pending | `act` → record the flags |

   The condition language compares scalars only — there is no "is this array
   non-empty" and no `OR` — so these are outputs rather than routing prose, and
   the two destructive ports are separate because "approval AND dispatch" is not
   expressible in one guard.

### 7.4 `riskyeats_editorial.decide` (`capability/riskyeats_editorial.rs`)

**This SOP decides and records. It does not replace the pipeline's code-level
guards.** They stay exactly where they are; nothing here writes production data,
and the publish steps go *through* the pipeline. The gate prompt says so
explicitly ("Approving does not disable any pipeline guard") and the integration
test asserts the phrase survives in the loaded SOP, because a future edit that
dropped it would be the exact regression the brief warns about.

1. **A lone uncorroborated news article never confirms a closure.**
   `is_lone_news_article()` is exactly `evidence.len() == 1 && that row is a
   non-official news article`. Tested both ways around the boundary: two news
   articles are corroboration by the policy's own wording, and an official record
   alone is not a lone article. A demotion publishes as an `alert` — the item
   still goes out, it just does not assert a closure.
2. **The article-wide fail-safe.** A roundup with `says_reopened` blocks a
   closure for **any** venue it names, whether or not the item is about that
   particular venue (asserted with a two-venue roundup and the item pointed at
   the other one). The exemption is **this venue's own adjacent permanence
   claim**, and adjacency is anchored on the **reopened** row: a claim about
   another venue does not lift it, and a claim separated from the reopening row
   by a third row does not either. Anchoring on the claim instead would let two
   claims about different venues vouch for each other — that was a real bug in
   the first implementation and the test now pins the anchored form.
3. **Share cards**: `<= 25` venues, `<= 30` days, worst severity first, metro +
   county in the header, every venue's town. Each is tested on both sides of its
   boundary, including that an **empty-string** header counts as missing and that
   equal severities are not a violation (only a *rise* in the list is).
4. **Any production-data change or ledger supersession requires operator
   approval**, for both flags separately and together. The gate is evaluated
   **before** the demotion, so an unapproved data change is never demoted into
   something that would still need an approval.

### 7.5 What the four SOPs share, and what the tests prove

Every one of the four:

- decides with a **pure function** — no clock, no I/O, no randomness, no model;
- routes on a **`switch` whose last port is a guard-less catch-all**, so an
  unroutable decision fails closed instead of silently completing the run;
- gates every destructive or operator-facing path behind a `kind: checkpoint`
  that **names an approval policy** (a named-but-missing policy fails closed);
- ends on **`mnemos.store`**, tagged with the SOP's own name, `terminal: true`;
- has **exactly the model steps the policy allows** — a drafter for
  `outward-send`'s two text kinds, one summariser everywhere else — each with a
  system prompt that says it cannot change the decision;
- is wired to **`manual` triggers only**. Nothing is deployed, enabled,
  scheduled, or attached to a live trigger in this phase.

`tests/sop_decision_set.rs` proves the properties a unit test cannot: that the
`SOP.md` files load through the **engine's own loader** and validate against the
**builtin capability registry**; that every decision shape routes to its own port
**through the engine's `evaluate_condition`**, and an unknown decision reaches
**only** the catch-all; that no step is unreachable or orphaned; that every
execute step has an owning agent; and that the gates are where the policy says
they are.

The same coupling the phase-1 replay test found — a boolean compared against the
string `"true"` — is pinned again here for `requires_approval`,
`needs_dispatch` and `may_publish`, by routing real decision payloads through
the engine's own evaluator rather than a reimplementation of it.

### 7.6 Two contract shapes, and the bug that found them

A review round caught a defect that no per-module unit test could have: each of
the four resolvers invented its own idea of where the record sits in the step
input, and `fleet_hygiene` guessed wrong. Two distinct shapes are in play and
both are now named:

| Contract | What the engine validates it against | Therefore |
|---|---|---|
| The step's `input:` (`SOP.md`) | the **piped payload** — the trigger event verbatim at step 1 (`engine.rs:6643`) | the record is the payload: `fleet-hygiene` and `outward-send` declare their record's keys at the top level |
| The capability's `input_schema` (`describe()`) | the **step input**: the authored `with` plane plus the `input` frame wrapping the payload (`types.rs:459`) | the record is declared **under `input`**, because `required: ["host"]` at the top level describes a shape the capability never receives |

The shared `capability::single_source` / `SourceError` now implements the
"exactly one source" rule once for all four, and distinguishes *absent* from
*ambiguous* rather than collapsing both into one message. An authored plane is
any key other than the `input` frame, so a `with: {}` step is payload-only.

`tests/sop_decision_set.rs::each_sops_declared_input_contract_accepts_the_payload_its_capability_reads`
closes the loop: for each SOP it validates a real payload against the step's own
declared `input:`, then dispatches that payload through the **capability
registry** — the path a real run takes — and requires a decision out. The unit
tests cannot do this because they feed each capability the shape its resolver
expects; only this test feeds it the shape the SOP declares.

## 8. Doctor and merge-train safety boundary (2026-10-22)

The SOP decides from measurements. Python senses and executes under independent
safety checks. Neither model text nor payload approval booleans authorize a purge,
restart, delegated fix or outward write. The executor consumes versioned JSON,
not an instruction interpreted by another model.

### 8.1 Decision and approval ownership

The doctor checks protected lanes, loops, known signatures, unschedulable work and
retry budgets in that order. Model suggestions can only release work at valid
confidence >= 0.7. Free-form fix tasks can contain restarts and are privileged:
they require operator approval even when a deterministic signature selected them.
`approved` and `standing_auto_approve` payload fields do not bypass a checkpoint.

The SOP approval broker and the Python scoped approval store are distinct. Every
SOP decision path reaches an operator checkpoint before dispatch or MNEMOS write.
The operator must review and record the executor's exact digest (kind and target
parts); the broker checkpoint is not automatically imported into that store.
Legacy gate-disable and blanket-auto-approve settings cannot authorize work.
The executor checks fresh healthy approval state, caps bulk work, excludes
protected jobs and reserves restart budget before attempting SSH.

### 8.2 One runtime safety backend

The runtime factory now accepts auto/file only. It defaults to
`$XDG_STATE_HOME/hive-doctor/state.json`, or
`$HOME/.local/state/hive-doctor/state.json`; `DOCTOR_STATE_PATH` overrides it.
Construction performs no I/O. Explicit bus/memory configurations fail startup.
The legacy backend classes remain available for offline replay and tests.

Corrupt or unavailable reads refuse writes. File updates compare the bytes read
under a cooperating-process lock, atomically replace, and fsync. A stale writer
refuses rather than overwriting unseen records. Pending state contains only local
mutations; replaying a whole stale cache could resurrect another writer's revoked
approval. Counter caches remain conservative; approval grants require a fresh read.

An existing bus deployment MUST be migrated by an operator: stop the writer,
export and verify all active safety records/approvals, import into the chosen file,
then enable the file-backed executor. Do not switch an existing deployment to a
new empty file: that would reset its limits. No migration or deployment occurs here.

### 8.3 Merge-train and audit

Python can fast-forward GIT-HOST only. It checks every resolved push URL against
GIT-HOST SSH or the configured canonical mount and refuses mirror configuration.
Repository failures appear in every emitted branch record. Unreadable cadence
refuses a cycle, and cadence must persist before CLI apply.

The SOP's former agent-shell write step is an operator checkpoint. Invoke the
checked Python executor separately. Outward records are review artifacts, not an
automatic dispatch protocol: an operator must construct a complete outward-send
request and pass its own approval gates. No public-forge executor is added.

Both decisions emit exact JSON facts and decisions in `content`; dispatch and
storage preserve it. The bounded model summarizer writes only `summary` and echoes
`content`, so MNEMOS records the decision rather than a model's reconstruction.

### 8.4 Rollout prerequisites

Nothing is deployed, scheduled or live-wired. Shadow measurement/decision runs
must use recording adapters: a manual trigger is not itself shadow mode. Compare
fixed-rule decisions and explain disagreements before any execution cutover.
Configure `bearer_token_env` or a private `bearer_token_file` for each adapter, plus `actor_urn` for Hive status reads. Credentials resolve at call time and never enter SOP payloads or serialized config.
Issue executor grants only from the operator CLI after comparing the exact action JSON and broker approval; each grant expires within 15 minutes and is spent once.
Run `python -m hive.workers.doctor_state_migrate` in dry-run mode before an explicit apply to a named empty file, after stopping the old writer.
Provide authenticated Hive/MNEMOS adapters, configure all checkpoint policies,
verify the state migration and scoped approval procedure, and obtain the required
runtime holding-crate exception before shipping. No default shell or outward
bridge should be enabled to fill these missing integration steps.
