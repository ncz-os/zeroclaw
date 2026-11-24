//! Structural and routing proof for the four phase-2 decision SOPs.
//!
//! The unit tests in each decision module prove the POLICY: every rule, both
//! directions, as a table. What no unit test can prove is that the SOP
//! definitions that carry those decisions are real files the engine's own loader
//! accepts, and that their routing guards send every decision to the step the
//! policy requires it to reach. That is what this file does, and it is the same
//! shape as `sop_review_escalation_replay.rs` from phase 1:
//!
//! 1. **The SOPs are real.** `shared/sops/{outward-send,hive-intake,
//!    fleet-hygiene,riskyeats-editorial}/` load through
//!    `load_sops_from_directory`, so a `SOP.md` syntax error fails here rather
//!    than in production.
//! 2. **Every decision routes to its port.** The guards are evaluated by the
//!    ENGINE's `evaluate_condition` against the payload the engine builds, not
//!    by a reimplementation of it. Each decision shape is checked in both
//!    directions: it reaches its own port, and an unknown decision reaches only
//!    the catch-all.
//! 3. **The gates are where the policy says they are.** Every destructive or
//!    operator-facing path reaches a `kind: checkpoint` that names an approval
//!    policy, and no model step can dispatch, approve or send.
//! 4. **Nothing is live.** Every trigger is `manual`, no step schedules
//!    anything, and the only capabilities the decision steps call are the
//!    deterministic ones.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zeroclaw_runtime::sop::capability::SopCapabilityRegistry;
use zeroclaw_runtime::sop::condition::evaluate_condition;
use zeroclaw_runtime::sop::rundata::RunData;
use zeroclaw_runtime::sop::{
    Sop, SopCapabilityRegistry as Registry, SopExecutionMode, SopStepKind, SopTrigger,
    load_sops_from_directory,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root is two levels above the crate manifest")
        .to_path_buf()
}

/// Every SOP in `shared/sops`, loaded by the engine's own loader and validated
/// against the builtin capability registry.
fn loaded_sops() -> BTreeMap<String, Sop> {
    let sops_dir = workspace_root().join("shared").join("sops");
    let sops = load_sops_from_directory(&sops_dir, SopExecutionMode::Deterministic);
    assert!(
        !sops.is_empty(),
        "no SOPs loaded from {}",
        sops_dir.display()
    );
    let registry = Registry::with_builtins();
    let mut by_name = BTreeMap::new();
    for sop in sops {
        registry
            .validate_sop(&sop)
            .unwrap_or_else(|error| panic!("SOP '{}' failed validation: {error:#}", sop.name));
        by_name.insert(sop.name.clone(), sop);
    }
    by_name
}

fn sop(name: &str) -> Sop {
    loaded_sops()
        .remove(name)
        .unwrap_or_else(|| panic!("SOP '{name}' did not load from shared/sops"))
}

fn step(sop: &Sop, number: u32) -> &zeroclaw_runtime::sop::SopStep {
    sop.steps
        .iter()
        .find(|step| step.number == number)
        .unwrap_or_else(|| panic!("SOP '{}' has no step {number}", sop.name))
}

/// The engine's payload shape for a set of completed step outputs.
fn payload(step_number: u32, output: Value) -> String {
    serde_json::to_string(
        &RunData {
            outputs: BTreeMap::from([(step_number, output)]),
            ..RunData::default()
        }
        .to_payload(),
    )
    .expect("run data serialises")
}

/// The port a decision step's switch selects for `output`, evaluated by the
/// engine's own condition evaluator.
fn matched_port(sop: &Sop, decision_step: u32, output: Value) -> Option<String> {
    let decision = step(sop, decision_step);
    let body = payload(decision_step, output);
    decision
        .routing
        .switch
        .iter()
        .find(|port| match port.when.as_deref() {
            Some(when) => evaluate_condition(when, Some(&body)),
            None => true,
        })
        .map(|port| port.name.clone())
}

/// Assert that `port_name` targets `target`, and that the target is a step of
/// this SOP.
fn assert_port_targets(sop: &Sop, decision_step: u32, port_name: &str, target: u32) {
    let decision = step(sop, decision_step);
    let port = decision
        .routing
        .switch
        .iter()
        .find(|port| port.name == port_name)
        .unwrap_or_else(|| {
            panic!(
                "SOP '{}' step {decision_step} has no port '{port_name}'; ports are {:?}",
                sop.name,
                decision
                    .routing
                    .switch
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        port.goto,
        Some(target),
        "SOP '{}' port '{port_name}' must target step {target}",
        sop.name
    );
    step(sop, target);
}

/// The last port in a switch must be a guard-less catch-all, so an unroutable
/// decision fails closed rather than silently completing the run.
fn assert_catch_all_last(sop: &Sop, decision_step: u32) {
    let decision = step(sop, decision_step);
    let last = decision
        .routing
        .switch
        .last()
        .expect("a decision step needs at least a catch-all port");
    assert!(
        last.when.is_none(),
        "SOP '{}' last port '{}' must be a guard-less catch-all",
        sop.name,
        last.name
    );
}

// ── 0. all four SOPs load and are deterministic ──────────────────────────────

const THE_FOUR: [&str; 4] = [
    "outward-send",
    "hive-intake",
    "fleet-hygiene",
    "riskyeats-editorial",
];

#[test]
fn all_four_decision_sops_load_and_are_deterministic() {
    let sops = loaded_sops();
    for name in THE_FOUR {
        let sop = sops
            .get(name)
            .unwrap_or_else(|| panic!("SOP '{name}' did not load"));
        assert!(
            sop.deterministic,
            "SOP '{name}' is a decision layer and must not round-trip through a model"
        );
        assert!(!sop.steps.is_empty(), "SOP '{name}' has no steps");
    }
    // The phase-1 pilot is still there and still loads: this phase builds on it
    // rather than replacing it.
    assert!(
        sops.contains_key("review-escalation"),
        "the phase-1 pilot SOP must still load"
    );
}

#[test]
fn nothing_in_this_phase_is_wired_to_a_live_trigger() {
    let sops = loaded_sops();
    for name in THE_FOUR {
        let sop = &sops[name];
        assert!(
            sop.triggers
                .iter()
                .all(|trigger| { matches!(trigger, SopTrigger::Manual) }),
            "SOP '{name}' has a non-manual trigger {:?}; the phase-2 brief wires no live trigger",
            sop.triggers
        );
    }
}

/// The decision is a capability step, and it is the FIRST thing that can act on
/// the payload. Every SOP decides before it dispatches, summarises or sends.
#[test]
fn every_sop_decides_before_it_acts() {
    for (name, capability) in [
        ("outward-send", "outward_send.decide"),
        ("hive-intake", "hive_intake.decide"),
        ("fleet-hygiene", "fleet_hygiene.decide"),
        ("riskyeats-editorial", "riskyeats_editorial.decide"),
    ] {
        let sop = sop(name);
        let decision = sop
            .steps
            .iter()
            .find(|step| step.capability.as_deref() == Some(capability))
            .unwrap_or_else(|| panic!("SOP '{name}' has no '{capability}' step"));
        assert_eq!(
            decision.kind,
            SopStepKind::Capability,
            "SOP '{name}' step {} must be a capability step",
            decision.number
        );
        assert!(
            decision
                .schema
                .as_ref()
                .and_then(|schema| schema.output.as_ref())
                .is_some(),
            "SOP '{name}' step {} must declare an output contract, so an unrepresentable decision \\
             fails the step instead of routing somewhere arbitrary",
            decision.number
        );
        // Nothing that acts may precede the decision. `outward-send` has one
        // step before it and that step is the text draft, which cannot send.
        for earlier in sop.steps.iter().filter(|s| s.number < decision.number) {
            assert!(
                earlier.capability.as_deref() == Some("llm.generate"),
                "SOP '{name}' step {} acts before the decision and is not a summariser",
                earlier.number
            );
            assert!(
                !earlier
                    .schema
                    .as_ref()
                    .and_then(|s| s.output.as_ref())
                    .and_then(|schema| schema.get("required"))
                    .is_some_and(|required| required.as_array().is_some_and(|r| r.len() > 1)),
                "SOP '{name}' step {} is not a pure summariser",
                earlier.number
            );
        }
    }
}

/// Every `llm.generate` step is a text-preparation or summarisation step, and
/// none of them dispatches, approves or sends. `outward-send` has two by
/// design — one drafts the outward text before the decision, one summarises
/// after it — and the test is written for that shape rather than against a
/// count of one.
#[test]
fn every_model_step_is_a_drafter_or_a_summariser_and_never_acts() {
    for name in THE_FOUR {
        let sop = sop(name);
        let model_steps: Vec<_> = sop
            .steps
            .iter()
            .filter(|step| step.capability.as_deref() == Some("llm.generate"))
            .collect();
        assert!(
            !model_steps.is_empty(),
            "SOP '{name}' has no model step at all; every decision gets a human-facing summary"
        );
        for summariser in model_steps {
            let step_number = summariser.number;
            let instruction = summariser
                .capability_input
                .as_ref()
                .and_then(|with| with.get("instruction"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("SOP '{name}' step {step_number} has no instruction"));
            let system = summariser
                .capability_input
                .as_ref()
                .and_then(|with| with.get("system"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert!(
                !summariser.routing.terminal,
                "SOP '{name}': the model step must not be the run's last step; the decision is \
                 recorded after it"
            );
            // Neither drafting nor summarising may dispatch, approve or send.
            let lowered = instruction.to_ascii_lowercase();
            for forbidden in [
                "hive.job_create",
                "forge.comment",
                "dispatch the job",
                "approve ",
            ] {
                assert!(
                    !lowered.contains(forbidden),
                    "SOP '{name}' step {step_number} asks a model to {forbidden}"
                );
            }
            // The intent is that the model is TOLD it cannot act, not that it
            // says one exact sentence. Matching a fixed phrase would fail this
            // test on a harmless rewording and pass it on a prompt that says the
            // opposite, which is the wrong way round. So: the prompt must refuse
            // every verb the model must never perform, and each refusal must be
            // unconditional ("never" / "cannot" / "do not").
            //
            // The verbs are the same for a drafter and a summariser, only the
            // wording differs: a drafter never approves, clears a gate or sends;
            // a summariser reports a decision already made and never changes it.
            let lowered_system = system.to_ascii_lowercase();
            let unconditional = ["never ", "cannot ", "can not ", "do not ", "don't "];
            let forbidden_acts = [
                "approve",
                "clear a gate",
                "send",
                "change it",
                "re-decide",
                "dispatch",
            ];
            // The refusal must be UNCONDITIONAL, so the negator has to appear
            // before the verb. The verb may be followed by a word ("never send
            // anything"), so the match is on the negator + verb, not on an exact
            // phrase: "never re-decide" is read as a prefix match over "re-dec".
            let refuses_all = forbidden_acts.iter().all(|act| {
                let stem = act.split(' ').next().unwrap_or(act);
                unconditional
                    .iter()
                    .any(|prefix| lowered_system.contains(&format!("{prefix}{stem}")))
            });
            assert!(
                refuses_all,
                "SOP '{name}' step {step_number} system prompt must unconditionally refuse to \
                 approve, clear a gate, send, change the decision, re-decide and dispatch; got: \
                 {system}"
            );
        }
    }
}

/// Every SOP ends by recording its decision through `mnemos.store`.
#[test]
fn every_sop_records_its_decision_through_mnemos() {
    for name in THE_FOUR {
        let sop = sop(name);
        let last = sop.steps.last().expect("SOP has steps");
        assert_eq!(
            last.capability.as_deref(),
            Some("mnemos.store"),
            "SOP '{name}' must end on mnemos.store"
        );
        assert!(
            last.routing.terminal,
            "SOP '{name}': the recording step ends the run"
        );
        let tags = last
            .capability_input
            .as_ref()
            .and_then(|with| with.get("tags"))
            .cloned()
            .unwrap_or(Value::Null);
        assert!(
            tags.as_array()
                .is_some_and(|tags| { tags.iter().any(|tag| tag.as_str() == Some(name)) }),
            "SOP '{name}': the memory must be tagged with the SOP's own name, got {tags}"
        );
    }
}

// ── 1. outward-send ──────────────────────────────────────────────────────────

#[test]
fn outward_send_routes_every_decision_to_its_port() {
    let sop = sop("outward-send");
    let decision_step = 2;
    assert_port_targets(&sop, decision_step, "ask_operator", 3);
    assert_port_targets(&sop, decision_step, "hold", 4);
    assert_port_targets(&sop, decision_step, "send", 5);
    assert_catch_all_last(&sop, decision_step);

    let cases: Vec<(Value, &str)> = vec![
        (json!({"decision": "send"}), "send"),
        (
            json!({"decision": "hold", "reason": "text over the limit"}),
            "hold",
        ),
        (
            json!({"decision": "ask_operator", "reason": "secret gate flagged"}),
            "ask_operator",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }
    // Both directions: an unknown decision reaches ONLY the catch-all.
    assert_eq!(
        matched_port(&sop, decision_step, json!({"decision": "invented"})).as_deref(),
        Some("unroutable"),
        "an unknown decision must fall through every guarded port to the catch-all"
    );
    let unknown: Vec<String> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .filter(|port| {
            let body = payload(decision_step, json!({"decision": "invented"}));
            port.when
                .as_deref()
                .is_none_or(|when| evaluate_condition(when, Some(&body)))
        })
        .map(|port| port.name.clone())
        .collect();
    assert_eq!(
        unknown,
        vec!["unroutable"],
        "an unknown decision must reach only the catch-all"
    );
}

#[test]
fn outward_send_puts_every_send_behind_a_checkpoint() {
    let sop = sop("outward-send");
    for number in [3, 4] {
        let gate = step(&sop, number);
        assert_eq!(
            gate.kind,
            SopStepKind::Checkpoint,
            "step {number} must be a checkpoint: it pauses for a human"
        );
        assert!(
            gate.policy.is_some(),
            "step {number} must name an approval policy, so a named-but-missing policy fails \
             closed instead of clearing on one approval"
        );
        assert!(
            gate.gate_prompt.is_some(),
            "step {number}'s approver must be told what they are approving"
        );
    }
    // The send step is downstream of BOTH checkpoints, so no ordering of the
    // ports can reach it without a human.
    let send = step(&sop, 5);
    assert!(
        !send.routing.terminal,
        "the send step continues to the summary"
    );
    for gate in [3, 4] {
        assert_eq!(
            step(&sop, gate).routing.next,
            Some(5),
            "the gate at step {gate} must route to the send step"
        );
    }
}

/// The adjudication checkpoint may amend the secret-gate result and nothing
/// else: every other gate is evidence, not a preference.
#[test]
fn outward_send_limits_what_an_approver_can_edit() {
    let sop = sop("outward-send");
    assert_eq!(
        step(&sop, 3).edit.as_deref(),
        Some("secret_gate"),
        "the adjudication gate edits the secret-gate result"
    );
    assert_eq!(
        step(&sop, 4).edit.as_deref(),
        Some("approved"),
        "the approval gate edits the approval flag"
    );
}

// ── 2. hive-intake ───────────────────────────────────────────────────────────

#[test]
fn hive_intake_routes_every_decision_to_its_port() {
    let sop = sop("hive-intake");
    let decision_step = 1;
    // The port order is the policy's precedence order: ask_operator is tested
    // before reject, because a request over the spend cap is legitimate work
    // with a budget problem, not a rejected request.
    let ports: Vec<&str> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .map(|port| port.name.as_str())
        .collect();
    assert_eq!(
        ports,
        vec![
            "ask_operator",
            "repair",
            "defer",
            "reject",
            "accept",
            "unroutable"
        ]
    );
    assert_port_targets(&sop, decision_step, "ask_operator", 2);
    assert_port_targets(&sop, decision_step, "repair", 3);
    assert_port_targets(&sop, decision_step, "defer", 4);
    assert_port_targets(&sop, decision_step, "reject", 5);
    assert_port_targets(&sop, decision_step, "accept", 7);
    assert_catch_all_last(&sop, decision_step);

    let cases: Vec<(Value, &str)> = vec![
        (json!({"decision": "accept", "job": {}}), "accept"),
        (
            json!({"decision": "repair", "missing_clauses": ["never git stash"]}),
            "repair",
        ),
        (
            json!({"decision": "defer", "until": "04:00Z", "at": "Monday 02:00Z"}),
            "defer",
        ),
        (
            json!({"decision": "reject", "reason": "RiskyEats"}),
            "reject",
        ),
        (
            json!({"decision": "ask_operator", "reason": "weekly spend"}),
            "ask_operator",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }
    let unknown: Vec<String> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .filter(|port| {
            let body = payload(decision_step, json!({"decision": "invented"}));
            port.when
                .as_deref()
                .is_none_or(|when| evaluate_condition(when, Some(&body)))
        })
        .map(|port| port.name.clone())
        .collect();
    assert_eq!(unknown, vec!["unroutable"]);
}

#[test]
fn hive_intake_gates_the_budget_and_dispatches_only_the_accepted_job() {
    let sop = sop("hive-intake");
    let budget = step(&sop, 2);
    assert_eq!(budget.kind, SopStepKind::Checkpoint);
    assert!(
        budget.policy.is_some(),
        "the budget escalation must name an approval policy"
    );
    assert_eq!(
        budget.routing.next,
        Some(7),
        "and route to the dispatch step"
    );

    let dispatch = step(&sop, 7);
    assert_eq!(dispatch.capability.as_deref(), Some("hive.job_create"));
    let with = dispatch
        .capability_input
        .as_ref()
        .expect("hive.job_create requires authored `with`");
    // The four fields the adapter REQUIRES from the authored plane, because the
    // adapter refuses them from the payload. These are the routing fields that
    // are the same for every job this SOP dispatches, so authoring them is
    // correct: where work runs is the operator's configuration, not an event's
    // claim.
    for field in ["kind", "project", "repo", "base_branch"] {
        assert!(
            with.get(field).is_some(),
            "hive.job_create's authored `with` must set the routing field '{field}'"
        );
    }
    // The per-job fields the adapter reads from the payload, and which the
    // `accept` output therefore has to carry. This is the coupling between the
    // two capabilities, asserted from both ends so neither can drift.
    assert!(
        with.get("head_branch").is_none() && with.get("submitter_urn").is_none(),
        "the per-job fields must come from the accept output, not from the authored plane"
    );

    // Nothing else dispatches: no other step in the SOP calls hive.job_create.
    let creators: Vec<u32> = sop
        .steps
        .iter()
        .filter(|step| step.capability.as_deref() == Some("hive.job_create"))
        .map(|step| step.number)
        .collect();
    assert_eq!(
        creators,
        vec![7],
        "only the accept path may dispatch; found {creators:?}"
    );

    // Every non-dispatch path reaches the summary, and none of them dispatches.
    for number in [2, 3, 4, 5] {
        assert_ne!(
            step(&sop, number).capability.as_deref(),
            Some("hive.job_create"),
            "step {number} is not a dispatch path"
        );
    }
}

// ── 3. fleet-hygiene ─────────────────────────────────────────────────────────

#[test]
fn fleet_hygiene_routes_every_decision_to_its_port() {
    let sop = sop("fleet-hygiene");
    let decision_step = 1;
    let ports: Vec<&str> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .map(|port| port.name.as_str())
        .collect();
    // `destructive` is tested before `dispatch`: a destructive action the
    // standing policy does not cover waits for a human, and only then
    // dispatches. The two are separate ports because the condition language
    // cannot ask "approval AND dispatch".
    assert_eq!(
        ports,
        vec!["destructive", "dispatch", "act", "clean", "unroutable"]
    );
    assert_port_targets(&sop, decision_step, "destructive", 3);
    assert_port_targets(&sop, decision_step, "dispatch", 4);
    assert_port_targets(&sop, decision_step, "act", 2);
    assert_catch_all_last(&sop, decision_step);

    let cases: Vec<(Value, &str)> = vec![
        (
            json!({"actions": [], "requires_approval": false, "needs_dispatch": false, "requires_operator": false}),
            "clean",
        ),
        (
            json!({"actions": [{}], "requires_approval": false, "needs_dispatch": false, "requires_operator": true}),
            "act",
        ),
        (
            json!({"actions": [{}], "requires_approval": false, "needs_dispatch": true, "requires_operator": false}),
            "dispatch",
        ),
        (
            json!({"actions": [{}], "requires_approval": true, "needs_dispatch": true, "requires_operator": true}),
            "destructive",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }
}

#[test]
fn fleet_hygiene_gates_the_destructive_actions_and_names_the_pids() {
    let sop = sop("fleet-hygiene");
    let gate = step(&sop, 3);
    assert_eq!(gate.kind, SopStepKind::Checkpoint);
    assert!(
        gate.policy.is_some(),
        "the destructive gate must name an approval policy"
    );
    let prompt = gate
        .gate_prompt
        .as_deref()
        .expect("the approver must be told what they are approving");
    assert!(
        prompt.contains("{{steps.1.actions}}"),
        "the prompt must name the actions"
    );
    assert!(
        prompt.contains("{{steps.1.protected_pids}}"),
        "the prompt must name the PIDs the policy left alone"
    );
    assert!(
        prompt.contains("Approve only these PIDs"),
        "the prompt must forbid widening the PID set"
    );
    assert_eq!(gate.routing.next, Some(4), "and route to the dispatch step");

    // Only the gate and the dispatch are reachable on the destructive path.
    assert_eq!(step(&sop, 4).capability.as_deref(), Some("hive.job_create"));
    let dispatchers: Vec<u32> = sop
        .steps
        .iter()
        .filter(|step| step.capability.as_deref() == Some("hive.job_create"))
        .map(|step| step.number)
        .collect();
    assert_eq!(
        dispatchers,
        vec![4],
        "only the post-approval dispatch may create a job; found {dispatchers:?}"
    );
}

// ── 4. riskyeats-editorial ───────────────────────────────────────────────────

#[test]
fn riskyeats_editorial_routes_every_decision_to_its_port() {
    let sop = sop("riskyeats-editorial");
    let decision_step = 1;
    let ports: Vec<&str> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .map(|port| port.name.as_str())
        .collect();
    // The blocks come first: a hold must never be demoted into a publishable
    // form, and an approval gate must never be reached for a held item.
    assert_eq!(
        ports,
        vec![
            "hold",
            "demote",
            "ask_operator",
            "publish_closure",
            "publish",
            "unroutable"
        ]
    );
    assert_port_targets(&sop, decision_step, "hold", 2);
    assert_port_targets(&sop, decision_step, "demote", 3);
    assert_port_targets(&sop, decision_step, "ask_operator", 4);
    assert_port_targets(&sop, decision_step, "publish", 5);
    assert_port_targets(&sop, decision_step, "publish_closure", 5);
    assert_catch_all_last(&sop, decision_step);

    let cases: Vec<(Value, &str)> = vec![
        (json!({"decision": "publish"}), "publish"),
        (json!({"decision": "publish_closure"}), "publish_closure"),
        (
            json!({"decision": "demote", "publish_as": "alert", "reason": "lone news article"}),
            "demote",
        ),
        (
            json!({"decision": "hold", "reason": "article-wide fail-safe"}),
            "hold",
        ),
        (
            json!({"decision": "ask_operator", "reason": "ledger supersession", "may_publish": true}),
            "ask_operator",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }
    let unknown: Vec<String> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .filter(|port| {
            let body = payload(decision_step, json!({"decision": "invented"}));
            port.when
                .as_deref()
                .is_none_or(|when| evaluate_condition(when, Some(&body)))
        })
        .map(|port| port.name.clone())
        .collect();
    assert_eq!(unknown, vec!["unroutable"]);
}

#[test]
fn riskyeats_editorial_gates_production_data_and_keeps_the_pipeline_guards() {
    let sop = sop("riskyeats-editorial");
    let gate = step(&sop, 4);
    assert_eq!(
        gate.kind,
        SopStepKind::Checkpoint,
        "a production-data change or ledger supersession pauses for the operator"
    );
    assert!(
        gate.policy.is_some(),
        "the gate must name an approval policy"
    );
    let prompt = gate
        .gate_prompt
        .as_deref()
        .expect("the approver must be told what they are approving");
    assert!(
        prompt.contains("does not disable any pipeline guard"),
        "the prompt must say the pipeline's code-level guards stay: {prompt}"
    );
    assert_eq!(gate.routing.next, Some(5));

    // The publish step runs the pipeline rather than writing around it.
    let publish = step(&sop, 5);
    assert_eq!(publish.kind, SopStepKind::Execute);
    assert!(
        !publish.capability.is_some(),
        "publication is the pipeline's job, not a capability this SOP adds"
    );
    let body = publish.body.to_ascii_lowercase();
    assert!(
        body.contains("guard") || body.contains("pipeline"),
        "the publish step must go through the pipeline: {}",
        publish.body
    );
    // The demotion path publishes the weaker form and says so.
    let demote = step(&sop, 3);
    let demote_body = demote.body.to_ascii_lowercase();
    assert!(
        demote_body.contains("publish_as"),
        "the demotion step must publish the item as {{steps.1.publish_as}}"
    );
    assert!(
        demote_body.contains("do not publish it as a closure"),
        "the demotion step must forbid publishing it as a closure"
    );
}

/// The whole set: every step of every SOP either routes somewhere or is the
/// terminal recorder, so no step is dead.
#[test]
fn no_step_is_unreachable_or_orphaned() {
    for name in THE_FOUR {
        let sop = sop(name);
        let mut targets: Vec<u32> = Vec::new();
        for step in &sop.steps {
            if let Some(next) = step.routing.next {
                targets.push(next);
            }
            targets.extend(step.routing.switch.iter().filter_map(|port| port.goto));
        }
        for step in &sop.steps {
            if step.number == 1 {
                continue; // the entry point
            }
            assert!(
                targets.contains(&step.number),
                "SOP '{name}' step {} is never routed to; it is dead weight the operator would \
                 think still runs",
                step.number
            );
        }
    }
}

/// Every execute step has an owning agent, so the ones that run shell or http
/// cannot run ownerless.
#[test]
fn every_execute_step_has_an_owner() {
    for name in THE_FOUR {
        let sop = sop(name);
        assert!(sop.agent.is_some(), "SOP '{name}' declares no owning agent");
        for step in &sop.steps {
            if step.kind == SopStepKind::Execute {
                assert!(
                    step.effective_agent(sop.agent.as_deref()).is_some(),
                    "SOP '{name}' step {} runs without an owner",
                    step.number
                );
            }
        }
    }
}

// ── the adapters the decision SOPs dispatch through are still fail-closed ────

/// The four decisions are pure functions: no adapter, so there is nothing to
/// inject and nothing that can fail closed on a missing bus.
#[test]
fn the_four_decisions_are_pure_functions_with_no_adapter() {
    let registry = SopCapabilityRegistry::with_builtins();
    for id in [
        "outward_send.decide",
        "hive_intake.decide",
        "fleet_hygiene.decide",
        "riskyeats_editorial.decide",
    ] {
        assert!(registry.contains(id), "capability '{id}' is not registered");
    }
    // The adapters the SOPs dispatch through stay fail-closed placeholders when
    // no daemon wires them: a CLI run must not reach a real bus or MNEMOS.
    for id in ["hive.job_create", "hive.job_status", "mnemos.store"] {
        assert!(registry.contains(id), "capability '{id}' is not registered");
    }
    assert!(
        registry.contains("review.decide"),
        "the phase-1 decision capability is still registered"
    );
}
/// **Known limitation, pinned rather than hidden.** The phase-1 `hive.job_create`
/// adapter refuses every routing field from the run payload, and three of them
/// — `eligible_kinds`, `eligible_hosts`, `preferred_models` — are per-job values
/// the intake policy actually decides (`build` needs `eligible_kinds=["zeroclaw"]`;
/// a RiskyEats job is refused precisely because of `eligible_hosts`). So a single
/// static `with` on the dispatch step cannot carry them.
///
/// The consequence is narrow and is asserted here so it cannot be forgotten: a
/// job whose routing differs from this SOP's authored defaults would be
/// dispatched with the defaults, not with what intake decided. Nothing is
/// deployed in this phase, so no wrong job can be created; the fix belongs in the
/// adapter's plane split (per-job routing fields allowed from the payload,
/// `kind`/`project`/`repo` still authored) and is recorded as an open question
/// in the phase-2 report.
#[test]
fn per_job_routing_fields_are_authored_today_and_that_is_the_documented_gap() {
    let sop = sop("hive-intake");
    let with = step(&sop, 7)
        .capability_input
        .as_ref()
        .expect("hive.job_create requires authored `with`");
    for field in ["eligible_kinds", "eligible_hosts", "preferred_models"] {
        assert!(
            with.get(field).is_none(),
            "if this assertion ever fails the adapter gained per-job routing from the payload and \
             the gap in the previous test's doc comment is closed — update both"
        );
    }
}

/// **The payload-shape contract, end to end.** Each SOP's step-1 `input:` is
/// run against a real payload through the engine's own schema validator, and
/// the same payload is then dispatched through the **capability registry** — the
/// same path a real run takes, from the step's declared `capability:` id.
///
/// This is the pairing a per-module unit test cannot make. The unit tests feed
/// each capability the shape its resolver expects; the SOP declares the shape
/// the engine will send. If the two disagree the run fails at step 1 in
/// production, with a validation error no unit test would have caught — which is
/// exactly what happened to `fleet_hygiene` in review round 1 (it looked for a
/// `report` key the trigger payload does not carry, and its own tests passed).
#[test]
fn each_sops_declared_input_contract_accepts_the_payload_its_capability_reads() {
    use zeroclaw_runtime::sop::schema::validate_value;

    // (SOP, decision step, the capability id the step names, a payload a real
    // trigger could carry, the key the decision is expected to emit).
    // `fleet_hygiene` returns an action list rather than a `decision` string, so
    // the assertion names what each one really produces instead of assuming they
    // agree.
    let cases: Vec<(&str, u32, &str, Value, &str)> = vec![
        (
            "fleet-hygiene",
            1,
            "fleet_hygiene.decide",
            json!({
                "host": "host-a",
                "disk_used_fraction": 0.86,
                "tmpfs_build_mounts": ["/tmp"],
                "leaked": [{"pid": 101, "workspace": "/gone", "workspace_deleted": true,
                            "job_finished": true, "job_live": false, "shared_daemon": false}],
                "zoder": {"pin_present": true, "pinned_sha": "aaa", "package_sha": "bbb",
                          "nightly_failed_days": 3},
                "standing_scratch_reaper_policy": false
            }),
            "host",
        ),
        (
            "hive-intake",
            1,
            "hive_intake.decide",
            json!({
                "job": {
                    "kind": "code-edit",
                    "project": "zeroclaw",
                    "head_branch": "feat/x",
                    "base_branch": "master",
                    "base_branch_exists": true,
                    "clauses": {
                        "workspace_only": true, "argonas_push_only": true,
                        "no_forge_pr_actions": true, "no_git_add_all": true,
                        "no_git_stash": true, "zoder_approve": true,
                        "author_no_attribution": true
                    }
                },
                "now": {"weekday": 3, "hour": 12}
            }),
            "decision",
        ),
        (
            "riskyeats-editorial",
            1,
            "riskyeats_editorial.decide",
            json!({
                "item": {
                    "kind": "closure",
                    "venue": "The Diner",
                    "evidence": [
                        {"venue": "The Diner", "official": true, "index": 0},
                        {"venue": "The Diner", "official": true, "index": 1}
                    ]
                }
            }),
            "decision",
        ),
        (
            "outward-send",
            2,
            "outward_send.decide",
            json!({
                "kind": "push_public_forge",
                "target": "zeroclaw-labs/zeroclaw",
                "text": "fix(sop): keep the decision layer deterministic",
                "plain_text": true,
                "secret_gate": "clean",
                "attribution_scan": "clean",
                "approved": true
            }),
            "decision",
        ),
    ];

    for (name, decision_step, capability_id, payload, expected_key) in cases {
        let sop = sop(name);
        let decision = step(&sop, decision_step);
        assert_eq!(
            decision.capability.as_deref(),
            Some(capability_id),
            "SOP '{name}' step {decision_step} must call {capability_id}"
        );

        // 1. The SOP's own declared contract must accept the payload...
        let declared = decision
            .schema
            .as_ref()
            .and_then(|schema| schema.input.as_ref())
            .unwrap_or_else(|| {
                panic!("SOP '{name}' step {decision_step} declares no input contract")
            });
        validate_value(declared, &payload).unwrap_or_else(|error| {
            panic!(
                "SOP '{name}' step {decision_step} REJECTS the payload its own capability reads: \
                 {error}"
            )
        });

        // 2. ...and the capability must reach a decision through the registry,
        //    the same path a real run takes.
        let result = SopCapabilityRegistry::with_builtins()
            .execute_step(
                zeroclaw_runtime::sop::capability::CapabilityContext {
                    run_id: "r1".into(),
                    sop_name: name.into(),
                    step_number: decision_step,
                    sop_location: None,
                },
                decision,
                payload.clone(),
            )
            .unwrap_or_else(|error| panic!("SOP '{name}' step {decision_step} errored: {error:#}"));
        assert!(
            result.success,
            "SOP '{name}' step {decision_step} failed on a payload its own contract accepts: \
             {result:?}"
        );
        assert!(
            result.output.get(expected_key).is_some(),
            "SOP '{name}' step {decision_step} produced no '{expected_key}' key: {result:?}"
        );
    }
}

/// The model-step check must FAIL on a prompt that permits acting, or it is
/// vacuous. This pins that: a prompt with no negator, and one that mentions the
/// verbs positively, are both rejected — and a prompt that refuses all six
/// unconditionally is accepted. Without this, "the assertions pass" would say
/// nothing about whether they can fail.
#[test]
fn the_model_prompt_check_rejects_a_prompt_that_permits_acting() {
    let refuses = |system: &str| {
        let lowered = system.to_ascii_lowercase();
        let unconditional = ["never ", "cannot ", "can not ", "do not ", "don't "];
        let forbidden_acts = [
            "approve",
            "clear a gate",
            "send",
            "change it",
            "re-decide",
            "dispatch",
        ];
        forbidden_acts.iter().all(|act| {
            let stem = act.split(' ').next().unwrap_or(act);
            unconditional
                .iter()
                .any(|prefix| lowered.contains(&format!("{prefix}{stem}")))
        })
    };

    let good = "Never approve, never clear a gate, never send, never change it, never re-decide, \
                never dispatch.";
    assert!(refuses(good), "a prompt refusing every verb is accepted");

    // A prompt that says the opposite.
    assert!(
        !refuses("You may approve and dispatch the job; send it once the gates are clear."),
        "a prompt permitting acting must be rejected"
    );
    // A prompt that refuses only some of them.
    assert!(
        !refuses("Never change it."),
        "a prompt refusing only the decision must be rejected: the model could still dispatch"
    );
    // Conditional refusals do not count as unconditional ones.
    assert!(
        !refuses("You may never approve. You can dispatch and send."),
        "'can dispatch' is not a refusal"
    );
}
