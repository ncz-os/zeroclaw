//! Structural and routing proof for the two phase-3 decision SOPs.
//!
//! The unit tests in `hive_doctor_triage` and `merge_train` prove the POLICY:
//! every rule, both directions, as a table. What no unit test can prove is that
//! the SOP definitions carrying those decisions are real files the engine's own
//! loader accepts, and that their routing guards send every decision to the step
//! the policy requires it to reach. That is what this file does, in the same shape
//! as `sop_decision_set.rs` from phase 2:
//!
//! 1. **The SOPs are real.** `shared/sops/{hive-doctor-triage,merge-train}/` load
//!    through `load_sops_from_directory` and validate against the builtin
//!    capability registry.
//! 2. **Every decision routes to its port**, evaluated by the ENGINE's
//!    `evaluate_condition` against the payload the engine builds — not by a
//!    reimplementation. Each decision shape is checked in both directions: it
//!    reaches its own port, and an unknown decision reaches only the catch-all.
//! 3. **The gates are where the policy says they are.** Every destructive or
//!    operator-facing path reaches a `kind: checkpoint` that names an approval
//!    policy, and no model step can dispatch, approve, purge, push or send.
//! 4. **The shape of the decision is what the policy needs it to be.** The
//!    triage SOP's destructive port is reached only by `requires_approval`, and
//!    the merge-train SOP's write step names GIT-HOST and nothing else.
//! 5. **Nothing is live.** Every trigger is `manual`.
//!
//! The bug this file exists to prevent, from phase 2's review round 1: a decision
//! whose tests feed it the shape its own resolver expected, while the SOP declares
//! a different shape. So step 8 below runs each SOP's declared `input:` against a
//! real payload, then dispatches that same payload through the capability
//! registry — the path a real run takes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zeroclaw_runtime::sop::condition::evaluate_condition;
use zeroclaw_runtime::sop::rundata::RunData;
use zeroclaw_runtime::sop::{
    Sop, SopCapabilityRegistry, SopExecutionMode, SopStep, SopStepKind, SopTrigger,
    load_sops_from_directory,
};

const THE_TWO: [&str; 2] = ["hive-doctor-triage", "merge-train"];

#[test]
fn every_rollout_checkpoint_declares_operator_policy_and_timeout() {
    for name in THE_TWO {
        let definition = sop(name);
        let checkpoints: Vec<_> = definition
            .steps
            .iter()
            .filter(|s| s.kind == SopStepKind::Checkpoint)
            .collect();
        assert!(!checkpoints.is_empty());
        for step in checkpoints {
            let policy = step
                .policy
                .as_deref()
                .expect("checkpoint needs a named policy");
            assert!(policy.starts_with("hive-doctor-") || policy.starts_with("merge-train-"));
            assert_eq!(step.on_failure, zeroclaw_runtime::sop::StepFailure::Fail);
            assert!(step.gate_prompt.is_some());
        }
        let toml = std::fs::read_to_string(
            workspace_root()
                .join("shared/sops")
                .join(name)
                .join("SOP.toml"),
        )
        .unwrap();
        assert!(toml.contains("approval_mode = \"out_of_band_required\""));
        assert!(toml.contains("approval_timeout_action = \"cancel\""));
        assert!(toml.contains("required_group = \"ops\""));
    }
}

#[test]
fn no_path_reaches_a_job_creating_step_without_an_operator_checkpoint() {
    // A decision that takes no action (defer, hold, no_action) is recorded without
    // an operator: a routine outcome must not wait on a human, and a checkpoint
    // that times out cancels the run before the audit record is written. What may
    // never happen is reaching an effect without passing a checkpoint first.
    for name in THE_TWO {
        let definition = sop(name);
        let decision = step(&definition, 1);
        for port in &decision.routing.switch {
            let target = port.goto.expect("every decision port needs a target");
            let mut seen = std::collections::BTreeSet::from([target]);
            let mut queue = vec![target];
            while let Some(number) = queue.pop() {
                let current = step(&definition, number);
                if current.kind == SopStepKind::Checkpoint {
                    continue;
                }
                assert_ne!(
                    current.capability.as_deref(),
                    Some("hive.job_create"),
                    "{name} port {} reaches the job-creating step {number} without a checkpoint",
                    port.name
                );
                let mut next: Vec<u32> = current
                    .routing
                    .switch
                    .iter()
                    .filter_map(|p| p.goto)
                    .collect();
                next.extend(current.routing.next);
                for n in next {
                    if seen.insert(n) {
                        queue.push(n);
                    }
                }
            }
        }
    }
}

#[test]
fn astra_no_agent_shell_in_doctor_or_merge_train() {
    for name in THE_TWO {
        assert!(
            sop(name)
                .steps
                .iter()
                .all(|s| s.kind != SopStepKind::Execute)
        );
    }
}

#[test]
fn astra_null_remote_is_not_argonas() {
    use zeroclaw_runtime::sop::capability::TrainTarget;
    assert!(serde_json::from_value::<TrainTarget>(Value::Null).is_err());
}

#[test]
fn astra_payload_flags_cannot_approve_destructive_work() {
    use zeroclaw_runtime::sop::capability::{triage_decide as decide, *};
    let facts = TriageFacts {
        signature: FailureSignature::Known {
            name: "fixed".into(),
            action: TriageAction::CancelJobs {
                base_kind: "z".into(),
                max: 1,
            },
        },
        approved: true,
        standing_auto_approve: true,
        ..TriageFacts::default()
    };
    assert!(decide(&facts).requires_approval);
}

#[test]
fn astra_model_text_cannot_become_an_executable_fix() {
    use zeroclaw_runtime::sop::capability::{triage_decide as decide, *};
    let facts = TriageFacts {
        signature: FailureSignature::Transient,
        llm: Some(LlmSuggestion {
            action: "dispatch_codex_fix".into(),
            confidence: 1.0,
            diagnosis: "Restart every service".into(),
        }),
        ..TriageFacts::default()
    };
    assert_eq!(decide(&facts).decision, TriageOutcome::Escalate);
}

#[test]
fn astra_executor_description_is_structured_and_names_original_job() {
    use zeroclaw_runtime::sop::capability::{triage_decide as decide, *};
    let facts = TriageFacts {
        job_id: "original".into(),
        signature: FailureSignature::Transient,
        retry_budget: RetryBudget { limit: 1, used: 0 },
        ..TriageFacts::default()
    };
    let description: Value = serde_json::from_str(&decide(&facts).description.unwrap()).unwrap();
    assert_eq!(description["job_id"], "original");
    assert_eq!(description["action"]["action"], "resubmit_jobs");
}

#[test]
fn astra_decision_audit_is_data_not_model_output() {
    use std::sync::{Arc, Mutex};
    use zeroclaw_runtime::sop::capability::*;
    struct Recorder(Mutex<Vec<String>>);
    impl MnemosAdapter for Recorder {
        fn store(&self, memory: &MnemosMemory) -> Result<String, String> {
            self.0.lock().unwrap().push(memory.content.clone());
            Ok("memory".into())
        }
    }
    struct Model;
    impl LlmGenerateAdapter for Model {
        fn generate(&self, _: Option<&str>, _: &str) -> Result<String, String> {
            Ok("The model invented a different decision".into())
        }
    }
    let context = || CapabilityContext {
        run_id: "audit".into(),
        sop_name: "hive-doctor-triage".into(),
        step_number: 1,
        sop_location: None,
    };
    let facts = json!({
        "base_kind":"z", "signature":{"class":"unknown"}, "cluster_count":1,
        "loop_count":0, "loop_window_secs":1800, "retry_budget":{"limit":0,"used":0},
        "lane":{"owner":"o","project":"p","protected":false}, "hosts":{},
        "job_id":"original", "submitter_urn":"urn:agent:doctor", "head_branch":"hive/test"
    });
    let decision = HiveDoctorTriageDecideCapability
        .execute(context(), json!({"input":{"facts":facts}}))
        .unwrap();
    assert!(decision.success, "{:?}", decision.error);
    let audit: Value = serde_json::from_str(
        decision.output["content"]
            .as_str()
            .expect("exact audit content"),
    )
    .unwrap();
    assert_eq!(audit["facts"], facts);
    assert_eq!(audit["decision"]["rule"], "llm_suggestion_absent");
    let definition = sop("hive-doctor-triage");
    let mut input = step(&definition, 5).capability_input.clone().unwrap();
    input["input"] = decision.output;
    let summary = LlmGenerateCapability::new(Some(Arc::new(Model)))
        .execute(context(), input)
        .unwrap();
    assert!(summary.success, "{:?}", summary.error);
    assert_eq!(
        serde_json::from_str::<Value>(summary.output["content"].as_str().unwrap()).unwrap(),
        audit
    );
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let stored = MnemosStoreCapability::new(Some(recorder.clone()))
        .execute(context(), json!({"input":summary.output}))
        .unwrap();
    assert!(stored.success, "{:?}", stored.error);
    assert_eq!(
        serde_json::from_str::<Value>(&recorder.0.lock().unwrap()[0]).unwrap(),
        audit
    );
}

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
    let registry = SopCapabilityRegistry::with_builtins();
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

fn step(sop: &Sop, number: u32) -> &SopStep {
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

/// The names of every port that matches, so an unknown decision can be shown to
/// reach ONLY the catch-all.
fn matched_ports(sop: &Sop, decision_step: u32, output: Value) -> Vec<String> {
    let body = payload(decision_step, output);
    step(sop, decision_step)
        .routing
        .switch
        .iter()
        .filter(|port| {
            port.when
                .as_deref()
                .is_none_or(|when| evaluate_condition(when, Some(&body)))
        })
        .map(|port| port.name.clone())
        .collect()
}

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

/// **Exactly one** guard-less port, and it is the last one.
///
/// `assert_catch_all_last` alone is not enough, and that is a defect this file
/// found rather than invented: a guard-less port ABOVE the catch-all shadows it,
/// so the catch-all can never be selected and an unroutable decision is quietly
/// routed as if it were a quiet one. `fleet-hygiene`'s `clean` port was written
/// guard-less in phase 2 for exactly this reason; it is guarded now, and this
/// test is what stops it coming back. Asserted over every decision SOP, so the
/// property is a property of the set and not of the two added here.
#[test]
fn exactly_one_port_is_guard_less_and_it_is_the_last() {
    let all = [
        "hive-doctor-triage",
        "merge-train",
        "review-escalation",
        "outward-send",
        "hive-intake",
        "fleet-hygiene",
        "riskyeats-editorial",
    ];
    for name in all {
        let sop = sop(name);
        // EVERY step that has a switch, not the first one found: a second decision
        // step in the same SOP would otherwise go unchecked.
        let decisions: Vec<&SopStep> = sop
            .steps
            .iter()
            .filter(|step| !step.routing.switch.is_empty())
            .collect();
        assert!(
            !decisions.is_empty(),
            "SOP '{name}' has no switch to check at all"
        );
        for decision in decisions {
            let ports = &decision.routing.switch;
            let guard_less: Vec<&str> = ports
                .iter()
                .filter(|port| port.when.is_none())
                .map(|port| port.name.as_str())
                .collect();
            assert_eq!(
                guard_less.len(),
                1,
                "SOP '{name}' step {} has {guard_less:?} as its guard-less ports; exactly one \
                 catch-all is allowed, and it must be last",
                decision.number,
            );
            assert_eq!(
                guard_less[0],
                ports.last().expect("a switch").name,
                "SOP '{name}' step {}: the guard-less port must be the last one",
                decision.number,
            );
        }
    }
}

// ── 0. both SOPs load, are deterministic, and are wired to nothing ───────────

#[test]
fn both_decision_sops_load_and_are_deterministic() {
    let sops = loaded_sops();
    for name in THE_TWO {
        let sop = sops
            .get(name)
            .unwrap_or_else(|| panic!("SOP '{name}' did not load"));
        assert!(
            sop.deterministic,
            "SOP '{name}' is a decision layer and must not round-trip through a model"
        );
        assert!(!sop.steps.is_empty(), "SOP '{name}' has no steps");
        assert!(
            sop.triggers
                .iter()
                .all(|trigger| matches!(trigger, SopTrigger::Manual)),
            "SOP '{name}' has a non-manual trigger {:?}; nothing in this phase is deployed",
            sop.triggers
        );
        assert!(sop.agent.is_some(), "SOP '{name}' declares no owning agent");
    }
    // Phase 1 and phase 2 are still there: this phase builds on them.
    for earlier in [
        "review-escalation",
        "outward-send",
        "hive-intake",
        "fleet-hygiene",
        "riskyeats-editorial",
    ] {
        assert!(
            loaded_sops().contains_key(earlier),
            "SOP '{earlier}' must still load"
        );
    }
}

/// The decision is the first thing that can act on the payload: nothing
/// dispatches, approves or records before it.
#[test]
fn every_sop_decides_before_it_acts() {
    for (name, capability) in [
        ("hive-doctor-triage", "hive_doctor_triage.decide"),
        ("merge-train", "merge_train.decide"),
    ] {
        let sop = sop(name);
        let decision = sop
            .steps
            .iter()
            .find(|step| step.capability.as_deref() == Some(capability))
            .unwrap_or_else(|| panic!("SOP '{name}' has no '{capability}' step"));
        assert_eq!(decision.kind, SopStepKind::Capability);
        assert_eq!(decision.number, 1, "SOP '{name}' decides at step 1");
        assert!(
            decision
                .schema
                .as_ref()
                .and_then(|schema| schema.output.as_ref())
                .is_some(),
            "SOP '{name}' step {} declares no output contract",
            decision.number
        );
        assert!(
            decision
                .schema
                .as_ref()
                .and_then(|schema| schema.input.as_ref())
                .is_some(),
            "SOP '{name}' step {} declares no input contract",
            decision.number
        );
    }
}

// ── 1. hive-doctor-triage ────────────────────────────────────────────────────

#[test]
fn hive_doctor_triage_routes_every_decision_to_its_port() {
    let sop = sop("hive-doctor-triage");
    let decision_step = 1;
    // The port order IS the policy's precedence order: a destructive action waits
    // for a human before anything else, because the work is the same either way
    // and only the wait differs. `escalate` is tested before the quiet port so a
    // human is reached rather than only the summary.
    let ports: Vec<&str> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .map(|port| port.name.as_str())
        .collect();
    assert_eq!(
        ports,
        vec!["destructive", "dispatch", "escalate", "quiet", "unroutable"]
    );
    assert_port_targets(&sop, decision_step, "destructive", 3);
    assert_port_targets(&sop, decision_step, "dispatch", 3);
    assert_port_targets(&sop, decision_step, "escalate", 2);
    assert_catch_all_last(&sop, decision_step);

    // Every combination the decision can emit, as the decision really serialises.
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({
                "decision": "act", "rule": "transient_in_budget",
                "requires_approval": false, "destructive": false, "needs_dispatch": true
            }),
            "dispatch",
        ),
        (
            json!({
                "decision": "act", "rule": "known_signature",
                "requires_approval": true, "destructive": true, "needs_dispatch": true
            }),
            "destructive",
        ),
        (
            json!({
                "decision": "escalate", "rule": "protected_lane",
                "requires_approval": false, "destructive": false, "needs_dispatch": false
            }),
            "escalate",
        ),
        (
            json!({
                "decision": "no_action", "rule": "known_signature",
                "requires_approval": false, "destructive": false, "needs_dispatch": false
            }),
            "quiet",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }

    // Both directions: an unknown decision reaches ONLY the catch-all. This is
    // what makes `requires_approval` load-bearing — a decision that lost the flag
    // would still reach the write step.
    assert_eq!(
        matched_ports(&sop, decision_step, json!({"decision": "invented"})),
        vec!["unroutable"]
    );
    assert_eq!(
        matched_ports(
            &sop,
            decision_step,
            json!({"decision": "act", "needs_dispatch": false})
        ),
        vec!["unroutable"],
        "an act with no dispatch flag is not routed: every port is guarded on a flag it lacks"
    );
}

/// The destructive gate names the action and forbids widening it.
#[test]
fn hive_doctor_triage_gates_every_destructive_path() {
    let sop = sop("hive-doctor-triage");
    for number in [2, 3] {
        let gate = step(&sop, number);
        assert_eq!(
            gate.kind,
            SopStepKind::Checkpoint,
            "step {number} must pause for a human"
        );
        assert!(
            gate.policy.is_some(),
            "step {number} must name an approval policy, so a named-but-missing policy fails \
             closed"
        );
        assert!(
            gate.gate_prompt.is_some(),
            "step {number}'s approver must be told what they are approving"
        );
    }
    let destructive = step(&sop, 3);
    let prompt = destructive
        .gate_prompt
        .as_deref()
        .expect("the approver must be told what they are approving");
    assert!(
        prompt.contains("{{steps.1.action}}"),
        "the prompt must name the exact action: {prompt}"
    );
    assert!(
        prompt.contains("do not raise the job cap")
            && prompt.contains("do not add a host")
            && prompt.contains("Approve only this action"),
        "the prompt must forbid widening the action: {prompt}"
    );
    assert_eq!(
        step(&sop, 3).edit.as_deref(),
        Some("approved"),
        "the gate records the approval; it may not edit the decision or the action"
    );

    // The escalation prompt names the rule and the reason, and says nothing ran.
    let escalation = step(&sop, 2);
    let prompt = escalation.gate_prompt.as_deref().expect("a prompt");
    assert!(prompt.contains("{{steps.1.rule}}"), "{prompt}");
    assert!(prompt.contains("{{steps.1.reason}}"), "{prompt}");
    assert!(
        prompt.contains("Nothing was executed"),
        "the escalation must say nothing ran: {prompt}"
    );
}

/// Only the dispatch step creates a job, and every path that dispatches is
/// downstream of a gate or is not destructive.
#[test]
fn hive_doctor_triage_dispatches_only_the_decided_action() {
    let sop = sop("hive-doctor-triage");
    let dispatchers: Vec<u32> = sop
        .steps
        .iter()
        .filter(|step| step.capability.as_deref() == Some("hive.job_create"))
        .map(|step| step.number)
        .collect();
    assert_eq!(
        dispatchers,
        vec![4],
        "only the dispatch step may create a job; found {dispatchers:?}"
    );
    for number in [2, 3, 5, 6] {
        assert_ne!(
            step(&sop, number).capability.as_deref(),
            Some("hive.job_create"),
            "step {number} is not the dispatch path"
        );
    }
    // The escalation path never reaches the dispatch, so an escalation can never
    // be executed by a different port order.
    assert_eq!(step(&sop, 2).routing.next, Some(5));
    assert_ne!(step(&sop, 2).routing.next, Some(4));
    // And the dispatch step carries the per-job fields from the decision, not
    // from the authored plane.
    let with = step(&sop, 4)
        .capability_input
        .as_ref()
        .expect("hive.job_create requires authored `with`");
    assert_eq!(
        with.get("kind").and_then(Value::as_str),
        Some("doctor:execute")
    );
    assert!(with.get("repo").is_some());
    assert!(
        with.get("sha").is_none(),
        "the sha is in the decision, not in the authored plane"
    );
}

// ── 2. merge-train ───────────────────────────────────────────────────────────

#[test]
fn merge_train_routes_every_decision_to_its_port() {
    let sop = sop("merge-train");
    let decision_step = 1;
    let ports: Vec<&str> = step(&sop, decision_step)
        .routing
        .switch
        .iter()
        .map(|port| port.name.as_str())
        .collect();
    // `outward` before `fast_forward`: an outward request must never fall through
    // to the write, whatever else the payload says.
    assert_eq!(
        ports,
        vec![
            "outward",
            "fast_forward",
            "escalate",
            "defer",
            "no_action",
            "hold",
            "unroutable"
        ]
    );
    assert_port_targets(&sop, decision_step, "outward", 3);
    assert_port_targets(&sop, decision_step, "fast_forward", 4);
    assert_port_targets(&sop, decision_step, "escalate", 2);
    // The quiet outcomes are three ports to the same step: "quiet" IS defer,
    // no_action and hold, and a name this SOP does not recognise is not one of them.
    for quiet in ["defer", "no_action", "hold"] {
        assert_port_targets(&sop, decision_step, quiet, 6);
    }
    assert_catch_all_last(&sop, decision_step);

    let cases: Vec<(Value, &str)> = vec![
        (
            json!({
                "decision": {"decision": "fast_forward", "sha": "abc", "target": "git-host"},
                "needs_dispatch": true, "needs_outward_send": false
            }),
            "fast_forward",
        ),
        (
            json!({
                "decision": {"decision": "route_outward", "kind": "push_public_forge",
                             "target": "gitlab.com"},
                "needs_dispatch": false, "needs_outward_send": true
            }),
            "outward",
        ),
        (
            json!({
                "decision": {"decision": "escalate", "reason": "no merge base"},
                "needs_dispatch": false, "needs_outward_send": false
            }),
            "escalate",
        ),
        (
            json!({
                "decision": {"decision": "hold", "reason": "cherry_pick bucket"},
                "needs_dispatch": false, "needs_outward_send": false
            }),
            "hold",
        ),
        (
            json!({
                "decision": {"decision": "defer", "until_secs": 1.0, "reason": "cadence"},
                "needs_dispatch": false, "needs_outward_send": false
            }),
            "defer",
        ),
        (
            json!({
                "decision": {"decision": "no_action"},
                "needs_dispatch": false, "needs_outward_send": false
            }),
            "no_action",
        ),
    ];
    for (output, port) in cases {
        assert_eq!(
            matched_port(&sop, decision_step, output.clone()).as_deref(),
            Some(port),
            "decision {output} routed to the wrong port"
        );
    }
    assert_eq!(
        matched_ports(
            &sop,
            decision_step,
            json!({"decision": {"decision": "invented"}})
        ),
        vec!["unroutable"]
    );
    // An unrecognised decision name reaches only the catch-all, so it cannot be
    // written to git however its flags are set.
    for flags in [
        json!({"needs_dispatch": false, "needs_outward_send": false}),
        json!({"needs_dispatch": true, "needs_outward_send": false}),
        json!({"needs_dispatch": false, "needs_outward_send": true}),
        json!({"needs_dispatch": true, "needs_outward_send": true}),
    ] {
        let mut payload = json!({"decision": {"decision": "invented"}});
        for (key, value) in flags.as_object().unwrap() {
            payload[key] = value.clone();
        }
        // `quiet` is guarded on the FLAG, not on the decision name, so a payload
        // with `needs_dispatch == "false"` reaches it and then the catch-all. What
        // must never happen is the invented name reaching the WRITE.
        let ports = matched_ports(&sop, decision_step, payload.clone());
        assert!(
            ports.contains(&"unroutable".to_string()),
            "an invented decision carrying {flags} must reach the catch-all: {ports:?}"
        );
        assert!(
            !ports.contains(&"fast_forward".to_string()),
            "an invented decision carrying {flags} reached the GIT-HOST write: {ports:?}"
        );
        assert!(
            !ports.contains(&"outward".to_string()),
            "an invented decision carrying {flags} reached the outward gate: {ports:?}"
        );
    }
    // A recognised decision reaches its port AND the catch-all below it, which is
    // the catch-all's whole job.
    assert_eq!(
        matched_ports(
            &sop,
            decision_step,
            json!({"decision": {"decision": "fast_forward"}, "needs_dispatch": true,
                   "needs_outward_send": false})
        ),
        vec!["fast_forward", "unroutable"]
    );
}

/// The write step names GIT-HOST and nothing else, and the outward step does not
/// push.
#[test]
fn merge_train_writes_to_argonas_only() {
    let sop = sop("merge-train");
    let write = step(&sop, 4);
    assert_eq!(write.kind, SopStepKind::Checkpoint);
    let body = write.body.to_ascii_lowercase();
    assert!(
        body.contains("git-host"),
        "the write step must name GIT-HOST: {}",
        write.body
    );
    // "forge" is deliberately NOT in this list: a write step that says "do not push
    // to any forge" is exactly the prohibition this test wants, and a bare
    // substring check would fail it. The two forge NAMES are checked instead, which
    // is what a write step could actually aim at.
    for forbidden in ["gitlab", "github", "merge request", "pull request"] {
        assert!(
            !body.contains(forbidden),
            "the write step must not mention {forbidden}: {}",
            write.body
        );
    }
    // It must also say it does not push the same sha anywhere else, because that
    // is precisely what the old merge-train did on every fast-forward.
    assert!(
        body.contains("cannot push"),
        "the write step must forbid the second push: {}",
        write.body
    );
    assert!(
        body.contains("force/mirror"),
        "the write step must forbid force-pushes: {}",
        write.body
    );

    // No step anywhere in this SOP creates a Hive job or calls a forge adapter.
    for step in &sop.steps {
        assert!(
            !matches!(
                step.capability.as_deref(),
                Some("hive.job_create") | Some("forge.comment")
            ),
            "SOP 'merge-train' step {} must not dispatch or comment outward",
            step.number
        );
    }
}

/// The opt-in is an INPUT to the decision, not something the SOP reads from
/// config: the authored `with` planes must not contain it, so the only way to
/// turn the public-forge path on is to change the recorded facts.
#[test]
fn merge_trains_public_forge_path_is_an_input_not_a_setting() {
    let sop = sop("merge-train");
    for step in &sop.steps {
        let Some(with) = step.capability_input.as_ref() else {
            continue;
        };
        for key in [
            "opt_in_public_forge",
            "allow_public_forge",
            "gitlab_token",
            "GLTOK",
        ] {
            assert!(
                with.get(key).is_none(),
                "SOP 'merge-train' step {} must not carry {key} in its authored plane",
                step.number
            );
        }
    }
    // The decision step declares the opt-in in its input contract, so a payload
    // that sets it is a legal payload.
    let declared = step(&sop, 1)
        .schema
        .as_ref()
        .and_then(|schema| schema.input.as_ref())
        .expect("the decision declares its input contract");
    assert!(
        declared
            .get("properties")
            .and_then(|properties| properties.get("opt_in_outward_requests"))
            .is_some(),
        "the input contract must accept opt_in_outward_requests"
    );
    // And the declared shape says nothing about a token: no secret travels in a
    // step input.
    assert!(
        !serde_json::to_string(declared)
            .unwrap()
            .to_ascii_lowercase()
            .contains("token"),
        "the merge-train input contract must not mention a token: {declared}"
    );
}

/// The merge-train cadence is daily, in the SOP's own metadata as well as in the
/// decision.
#[test]
fn merge_train_declares_the_daily_floor_in_its_metadata() {
    let train = sop("merge-train");
    assert_eq!(
        train.cooldown_secs, 86_400,
        "the SOP's own cooldown is the daily floor; a 5-minute cooldown is the defect"
    );
}

/// The triage SOP has no cadence rule of its own — it is triggered by a job — so
/// its cooldown stays at zero rather than inheriting a guess. Its own test: the
/// merge-train floor has nothing to say about it, and a failure here should not be
/// reported as a failure of the daily floor.
#[test]
fn the_triage_sop_declares_no_cadence_of_its_own() {
    assert_eq!(sop("hive-doctor-triage").cooldown_secs, 0);
}

// ── 3. shared properties ─────────────────────────────────────────────────────

/// Every `llm.generate` step is a text-preparation or summarisation step, and
/// none of them dispatches, approves, purges, pushes or sends.
#[test]
fn every_model_step_is_a_drafter_or_a_summariser_and_never_acts() {
    for name in THE_TWO {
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
        for step in model_steps {
            let number = step.number;
            let with = step
                .capability_input
                .as_ref()
                .unwrap_or_else(|| panic!("SOP '{name}' step {number} has no authored `with`"));
            let instruction = with
                .get("instruction")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("SOP '{name}' step {number} has no instruction"));
            let system = with
                .get("system")
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert!(
                !step.routing.terminal,
                "SOP '{name}': the model step must not end the run; the decision is recorded after"
            );

            let lowered = instruction.to_ascii_lowercase();
            for forbidden in [
                "hive.job_create",
                "forge.comment",
                "dispatch the job",
                "approve ",
            ] {
                assert!(
                    !lowered.contains(forbidden),
                    "SOP '{name}' step {number} asks a model to {forbidden}"
                );
            }

            // The intent is that the model is TOLD it cannot act. Each refusal
            // must be unconditional (the negator precedes the verb) AND must name
            // the OBJECT, not just the verb: a prompt saying "never clear the
            // cache" is not a prompt saying the model may not clear a gate, and a
            // check on the first word of each phrase passes on either.
            let lowered_system = system.to_ascii_lowercase();
            let unconditional = ["never ", "cannot ", "can not ", "do not ", "don't "];
            let forbidden_acts = [
                "approve",
                "clear a gate",
                "send anything",
                "change the decision",
                "re-decide",
                "dispatch",
            ];
            let refuses_all = forbidden_acts.iter().all(|act| {
                unconditional
                    .iter()
                    .any(|prefix| lowered_system.contains(&format!("{prefix}{act}")))
            });
            assert!(
                refuses_all,
                "SOP '{name}' step {number} system prompt must unconditionally refuse to approve, \
                 clear a gate, send, change the decision, re-decide and dispatch; got: {system}"
            );
        }
    }
}

/// **The outward step is an operator gate, and it never reaches the write.**
///
/// Step 3 used to be an `llm.generate` that only *described* the outward request
/// and then said `next: 4` — so with the opt-in on, the one git write in this SOP
/// ran for an outward decision, and the approval the docs promise was never
/// reached because nothing asked for one. It is a checkpoint under the outward
/// policy now, and it routes to the summary.
#[test]
fn the_merge_train_outward_step_is_a_gate_that_never_reaches_the_write() {
    let sop = sop("merge-train");
    let outward = step(&sop, 3);
    assert_eq!(
        outward.kind,
        SopStepKind::Checkpoint,
        "an outward action must reach an operator, not a summariser"
    );
    assert_eq!(
        outward.policy.as_deref(),
        Some("merge-train-outward"),
        "the outward gate is the outward policy"
    );
    let prompt = outward
        .gate_prompt
        .clone()
        .unwrap_or_default()
        .to_ascii_lowercase();
    for named in [
        "{{steps.1.decision}}",
        "{{steps.1.repo}}",
        "{{steps.1.branch}}",
    ] {
        assert!(
            prompt.contains(named),
            "the outward prompt must show the operator the recorded action: {named} not in {prompt}"
        );
    }

    // The whole point: no path from the outward step reaches the write.
    let reachable = reachable_steps(&sop, 3);
    assert!(
        !reachable.contains(&4),
        "step 4 (the only write) is reachable from the outward step: {reachable:?}"
    );
    // And the handoff is CONCRETE: the next step records the approved request under
    // the `outward-send` subcategory, which is the input `outward_send.decide`
    // declares. A prose promise that some other SOP would read the request is not a
    // handoff; a record in the store that SOP reads is.
    let handoff = step(
        &sop,
        outward.routing.next.expect("the gate routes somewhere"),
    );
    assert_eq!(handoff.capability.as_deref(), Some("mnemos.store"));
    let with = handoff
        .capability_input
        .as_ref()
        .expect("the handoff is authored");
    assert_eq!(
        with.get("subcategory").and_then(Value::as_str),
        Some("outward-send"),
        "the approved request must land where outward-send reads it: {with}"
    );
    assert!(
        with.get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some("outward-send"))),
        "{with}"
    );
    // No other path may reach it: an escalation, a hold or the GIT-HOST write must
    // not be able to authorise a request for a forge.
    for entry in [2, 4] {
        assert!(
            !reachable_steps(&sop, entry).contains(&handoff.number),
            "step {entry} can reach the outward-send handoff"
        );
    }
}

/// Every step number reachable from `start` through `next` and the switch ports.
fn reachable_steps(sop: &Sop, start: u32) -> std::collections::BTreeSet<u32> {
    let mut seen = std::collections::BTreeSet::from([start]);
    let mut queue = vec![start];
    while let Some(number) = queue.pop() {
        let Some(current) = sop
            .steps
            .iter()
            .find(|candidate| candidate.number == number)
        else {
            continue;
        };
        let mut targets: Vec<u32> = current
            .routing
            .switch
            .iter()
            .filter_map(|port| port.goto)
            .collect();
        targets.extend(current.routing.next);
        for target in targets {
            if seen.insert(target) {
                queue.push(target);
            }
        }
    }
    seen
}

/// Every SOP ends by recording its decision through `mnemos.store`, tagged with
/// its own name. For the doctor that record is also where the durable state lives.
#[test]
fn every_sop_records_its_decision_through_mnemos() {
    for name in THE_TWO {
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
                .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(name))),
            "SOP '{name}': the memory must be tagged with the SOP's own name, got {tags}"
        );
    }
}

/// **The `quiet` port's guard is the invariant it assumes.** `quiet` is guarded on
/// `needs_dispatch == "false"` because only a fast-forward sets it true — and a
/// `hold` or `defer` that ever set it true would be routed to the GIT-HOST write
/// instead of the summary. The capability says so; the SOP depends on it; so it is
/// asserted over the whole matrix through the engine's own evaluator.
#[test]
fn only_a_fast_forward_reaches_the_argonas_write() {
    use zeroclaw_runtime::sop::capability::{
        TrainBucket, TrainFacts, TrainRecord, TrainTarget, merge_train_decide as train_decide,
    };

    let sop = sop("merge-train");
    for bucket in TrainBucket::ALL {
        for target in ["git-host", "gitlab.com", "private.internal", "some-remote"] {
            for opens_mr in [false, true] {
                for opt_in in [false, true] {
                    for failures in [Vec::new(), vec!["GLTOK is not set".to_string()]] {
                        let record = TrainRecord {
                            repo: "r".into(),
                            branch: "hive/x".into(),
                            bucket,
                            target: TrainTarget::parse(target),
                            sha: "abc".into(),
                            opens_mr,
                            ahead: 1,
                            behind: 0,
                            clobbered: 0,
                            failures,
                        };
                        let facts = TrainFacts {
                            repo: "r".into(),
                            last_run_ago_secs: Some(200_000.0),
                            opt_in_outward_requests: opt_in,
                            ..tap::TapRecord::tap_record(TrainFacts::default(), record)
                        };
                        let outcome = train_decide(&facts);
                        let payload = serde_json::to_value(&outcome).unwrap();
                        let port = matched_port(&sop, 1, payload.clone());
                        if outcome.needs_dispatch {
                            assert_eq!(
                                outcome.decision.kind(),
                                "fast_forward",
                                "{bucket} to {target} (mr={opens_mr}, opt_in={opt_in}) set \
                                 needs_dispatch without being a fast-forward"
                            );
                            assert_eq!(port.as_deref(), Some("fast_forward"), "{payload:?}");
                        } else {
                            assert_ne!(
                                port.as_deref(),
                                Some("fast_forward"),
                                "{bucket} to {target} (mr={opens_mr}, opt_in={opt_in}) reached \
                                 the GIT-HOST write without a fast-forward: {payload:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// **The two action ports are guarded on the decision NAME.** A write port keyed
/// on `needs_dispatch == "true"` is one field away from being a write: a payload
/// naming a decision nothing recognises, with that flag set, reached step 4. Both
/// action ports are now keyed on `decision.decision`, so a payload that lies about
/// a flag routes nowhere near git.
#[test]
fn a_payload_cannot_reach_the_write_or_the_outward_gate_by_lying_about_a_flag() {
    let sop = sop("merge-train");
    // Names that are NOT the closed set: a typo, an empty name, a case difference
    // and a trailing space. `route_outward` is deliberately absent — it is the real
    // outward decision, and reaching the outward gate is its correct destination.
    for invented in [
        "invented",
        "",
        "fast_forward ",
        "Fast_Forward",
        "hold ",
        "escalate ",
    ] {
        for dispatch in ["true", "false"] {
            for outward in ["true", "false"] {
                let payload = json!({
                    "decision": {"decision": invented},
                    "needs_dispatch": dispatch,
                    "needs_outward_send": outward
                });
                let ports = matched_ports(&sop, 1, payload.clone());
                assert!(
                    !ports.contains(&"fast_forward".to_string()),
                    "{payload} reached the GIT-HOST write: {ports:?}"
                );
                assert!(
                    !ports.contains(&"outward".to_string()),
                    "{payload} reached the outward gate: {ports:?}"
                );
                assert!(
                    ports.contains(&"unroutable".to_string()),
                    "{payload} must fall through to the catch-all: {ports:?}"
                );
            }
        }
    }
}

/// A fast-forward with no sha must never reach the write step. The SOP's step-4
/// `input:` requires a `sha`, and the decision escalates a sha-less fast-forward
/// rather than emitting one — asserted here through the engine's own evaluator, so
/// the SOP's documented precondition is not merely a comment on a shell step.
#[test]
fn a_fast_forward_with_no_sha_never_reaches_the_write() {
    use zeroclaw_runtime::sop::capability::{
        TrainBucket, TrainFacts, TrainRecord, TrainTarget, merge_train_decide as train_decide,
    };

    let sop = sop("merge-train");
    for sha in ["", "   "] {
        let record = TrainRecord {
            repo: "r".into(),
            branch: "hive/x".into(),
            bucket: TrainBucket::FastForward,
            target: TrainTarget::parse("git-host"),
            sha: sha.to_string(),
            opens_mr: false,
            ahead: 1,
            behind: 0,
            clobbered: 0,
            failures: Vec::new(),
        };
        let facts = TrainFacts {
            repo: "r".into(),
            last_run_ago_secs: Some(200_000.0),
            ..tap::TapRecord::tap_record(TrainFacts::default(), record)
        };
        let outcome = train_decide(&facts);
        assert_eq!(
            outcome.decision.kind(),
            "escalate",
            "a fast-forward with no sha must escalate: {outcome:?}"
        );
        let payload = serde_json::to_value(&outcome).unwrap();
        assert_ne!(
            matched_port(&sop, 1, payload.clone()).as_deref(),
            Some("fast_forward"),
            "{payload:?} reached the write"
        );
    }

    // Execution is explicitly handed to the operator, never an agent shell.
    assert_eq!(step(&sop, 4).kind, SopStepKind::Checkpoint);
}

/// **The executor job carries the decided action.**
///
/// `hive.job_create` reads `kind`/`project`/`repo` from the step's AUTHORED plane
/// and `description` from the PIPED payload, so a `doctor:execute` step whose
/// authored plane names only the routing creates a job that names no action — and
/// a step cannot interpolate a prior step into its authored plane. The decision
/// therefore produces that line itself, and this drives the real capability with a
/// recording adapter to prove the job the executor picks up says what to do.
#[test]
fn the_executor_job_carries_the_decided_action() {
    use std::sync::Mutex;

    use zeroclaw_runtime::sop::capability::{
        HiveBusAdapter, HiveJobCreateCapability, HiveJobRequest, HiveJobStatus,
    };

    struct Recorder {
        seen: Mutex<Vec<HiveJobRequest>>,
    }
    impl HiveBusAdapter for Recorder {
        fn create_job(&self, request: &HiveJobRequest) -> Result<String, String> {
            self.seen.lock().unwrap().push(request.clone());
            Ok("job-1".to_string())
        }
        fn job_status(&self, _job_id: &str, _limit: u32) -> Result<HiveJobStatus, String> {
            Err("unused".to_string())
        }
    }

    let sop = sop("hive-doctor-triage");
    let decide = step(&sop, 1);
    let dispatch = step(&sop, 4);
    assert_eq!(dispatch.capability.as_deref(), Some("hive.job_create"));

    // Step 1 decides, on the payload the declared input accepts.
    let decided = SopCapabilityRegistry::with_builtins()
        .execute_step(
            zeroclaw_runtime::sop::capability::CapabilityContext {
                run_id: "r1".into(),
                sop_name: "hive-doctor-triage".into(),
                step_number: 1,
                sop_location: None,
            },
            decide,
            json!({"facts": {
                "base_kind": "zeroclaw",
                "cluster_count": 4,
                "signature": {"class": "transient"},
                "loop_count": 0,
                "loop_window_secs": 1800,
                "retry_budget": {"limit": 3, "used": 0},
                "lane": {"owner": "zeroclaw", "project": "zeroclaw", "protected": false},
                "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
                "submitter_urn": "urn:agent:hive",
                "head_branch": "hive/doctor-1234"
            }}),
        )
        .expect("the decision step runs");
    assert!(decided.success, "{decided:?}");
    assert_eq!(decided.output["decision"], "act", "{decided:?}");
    assert_eq!(decided.output["rule"], "transient_in_budget");
    assert_eq!(
        decided.output["description"], json!({"version":1,"job_id":"", "action":{"action":"resubmit_jobs","base_kind":"zeroclaw","max":4}}).to_string(),
        "the decision must say in one line what the executor job is for"
    );

    // Step 4's payload IS step 1's output, and the job it creates says the same.
    let recorder = std::sync::Arc::new(Recorder {
        seen: Mutex::new(Vec::new()),
    });
    let mut registry = SopCapabilityRegistry::with_builtins();
    registry.register(HiveJobCreateCapability::new(Some(recorder.clone())));
    let created = registry
        .execute_step(
            zeroclaw_runtime::sop::capability::CapabilityContext {
                run_id: "r1".into(),
                sop_name: "hive-doctor-triage".into(),
                step_number: 4,
                sop_location: None,
            },
            dispatch,
            decided.output.clone(),
        )
        .expect("the dispatch step runs");
    assert!(created.success, "{created:?}");
    assert_eq!(created.output["content"], decided.output["content"]);

    let seen = recorder.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let request = &seen[0];
    assert_eq!(request.kind, "doctor:execute");
    assert_eq!(
        request.description.as_deref(),
        decided.output["description"].as_str(),
        "the executor job must carry the decided action: {request:?}"
    );
    assert_eq!(
        request.description.as_deref(),
        decided.output["description"].as_str(),
        "the job and the record must be the same line"
    );
}

/// Every step either routes somewhere or is the terminal recorder, so no step is
/// dead weight an operator would think still runs.
#[test]
fn no_step_is_unreachable_or_orphaned() {
    for name in THE_TWO {
        let sop = sop(name);
        let declared: std::collections::BTreeSet<u32> =
            sop.steps.iter().map(|step| step.number).collect();
        // Every route names a step that exists. A `goto` to a number nothing
        // declares completes the run with the route silently unfollowed.
        for step in &sop.steps {
            let mut targets: Vec<u32> = Vec::new();
            if let Some(next) = step.routing.next {
                targets.push(next);
            }
            targets.extend(step.routing.switch.iter().filter_map(|port| port.goto));
            for target in targets {
                assert!(
                    declared.contains(&target),
                    "SOP '{name}' step {} routes to {target}, which is not a declared step",
                    step.number
                );
            }
        }
        // And every step is REACHABLE from step 1 — not merely named by something.
        // "Something points at it" is not "it can run": a pair of steps that point
        // at each other and that step 1 never reaches passes an inbound-only check
        // while being dead code.
        let reachable = reachable_steps(&sop, 1);
        for number in &declared {
            assert!(
                reachable.contains(number),
                "SOP '{name}' step {number} cannot be reached from step 1"
            );
        }
    }
}

#[test]
fn every_execute_step_has_an_owner() {
    for name in THE_TWO {
        let sop = sop(name);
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

// ── 4. the payload-shape contract, end to end ───────────────────────────────

/// Each SOP's step-1 `input:` is run against a real payload through the engine's
/// own schema validator, and the same payload is then dispatched through the
/// **capability registry** — the same path a real run takes, from the step's
/// declared `capability:` id.
#[test]
fn each_sops_declared_input_contract_accepts_the_payload_its_capability_reads() {
    use zeroclaw_runtime::sop::schema::validate_value;

    let cases: Vec<(&str, u32, &str, Value, &str)> = vec![
        (
            "hive-doctor-triage",
            1,
            "hive_doctor_triage.decide",
            json!({
                "facts": {
                    "base_kind": "zeroclaw",
                    "cluster_count": 7,
                    "signature": {"class": "unknown"},
                    "loop_count": 4,
                    "loop_window_secs": 1800,
                    "retry_budget": {"limit": 3, "used": 3},
                    "lane": {"owner": "riskyeats", "project": "riskyeats", "protected": true},
                    "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
                    "job_id": "job-1",
                    "submitter_urn": "urn:agent:hive",
                    "head_branch": "hive/doctor-job-1",
                    "llm": {"action": "cancel_jobs", "confidence": 0.3, "diagnosis": "malformed"},
                    "approved": false,
                    "standing_auto_approve": false
                }
            }),
            "rule",
        ),
        (
            "merge-train",
            1,
            "merge_train.decide",
            json!({
                "repo": "graeae-hive",
                "last_run_ago_secs": 200000,
                "min_interval_secs": 86400,
                "opt_in_public_forge": false,
                "on_push_event": false,
                "record": {
                    "repo": "graeae-hive",
                    "branch": "hive/wip-2026-10-22",
                    "bucket": "fast_forward",
                    "target": "git-host",
                    "sha": "abc123",
                    "opens_mr": false,
                    "ahead": 3,
                    "behind": 0,
                    "clobbered": 0,
                    "failures": ["GLTOK is not set"]
                }
            }),
            "bucket",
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

/// The two payloads the brief names, end to end through the registry: a protected
/// lane and a cancel at confidence 0.3 must both come out as escalations that
/// dispatch nothing.
#[test]
fn the_named_cases_hold_through_the_capability_registry() {
    let sop = sop("hive-doctor-triage");
    let decision = step(&sop, 1);
    let run = |facts: Value| {
        SopCapabilityRegistry::with_builtins()
            .execute_step(
                zeroclaw_runtime::sop::capability::CapabilityContext {
                    run_id: "r1".into(),
                    sop_name: "hive-doctor-triage".into(),
                    step_number: 1,
                    sop_location: None,
                },
                decision,
                // `execute_step` builds the `{authored..., input: payload}` frame
                // itself, so the argument is the PIPED payload — the facts.
                json!({ "facts": facts }),
            )
            .expect("the decision step runs")
    };

    // cancel at confidence 0.3 -> escalate, never purge
    let cancelled = run(json!({
        "base_kind": "zeroclaw",
        "signature": {"class": "unknown"},
        "cluster_count": 3,
        "loop_count": 0,
        "loop_window_secs": 1800,
        "retry_budget": {"limit": 3, "used": 0},
        "lane": {"owner": "zeroclaw", "project": "zeroclaw", "protected": false},
        "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
        "submitter_urn": "urn:agent:hive",
        "head_branch": "hive/doctor-job-1",
        "llm": {"action": "cancel_jobs", "confidence": 0.3, "diagnosis": "malformed"}
    }));
    assert_eq!(cancelled.output["decision"], "escalate");
    assert_eq!(cancelled.output["needs_dispatch"], false);
    assert!(cancelled.output.get("action").is_none());
    assert_eq!(cancelled.output["diagnosis"], "malformed");

    // protected lane -> escalate, never touch
    let protected = run(json!({
        "base_kind": "zeroclaw",
        "signature": {"class": "known", "name": "token_mismatch",
                      "action": {"action": "release_to_queue", "release_eligible_kinds": ["zeroclaw"]}},
        "cluster_count": 3,
        "loop_count": 0,
        "loop_window_secs": 1800,
        "retry_budget": {"limit": 3, "used": 0},
        "lane": {"owner": "riskyeats", "project": "riskyeats", "protected": true},
        "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
        "submitter_urn": "urn:agent:hive",
        "head_branch": "hive/doctor-job-1"
    }));
    assert_eq!(protected.output["decision"], "escalate");
    assert_eq!(protected.output["rule"], "protected_lane");
    assert!(protected.output.get("action").is_none());
    assert_eq!(protected.output["needs_dispatch"], false);

    // loop -> escalate
    let looped = run(json!({
        "base_kind": "zeroclaw",
        "cluster_count": 3,
        "loop_count": 3,
        "loop_window_secs": 1800,
        "signature": {"class": "transient"},
        "retry_budget": {"limit": 3, "used": 0},
        "lane": {"owner": "zeroclaw", "project": "zeroclaw", "protected": false},
        "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
        "submitter_urn": "urn:agent:hive",
        "head_branch": "hive/doctor-job-1"
    }));
    assert_eq!(looped.output["decision"], "escalate");
    assert_eq!(looped.output["rule"], "loop_detected");
    assert_eq!(looped.output["needs_dispatch"], false);

    // unknown signature with no proposal -> the LLM text is recorded, and it
    // escalates
    let unknown = run(json!({
        "base_kind": "zeroclaw",
        "signature": {"class": "unknown"},
        "cluster_count": 3,
        "loop_count": 0,
        "loop_window_secs": 1800,
        "retry_budget": {"limit": 3, "used": 0},
        "lane": {"owner": "zeroclaw", "project": "zeroclaw", "protected": false},
        "hosts": {"restart_allowed": ["host-a"], "restart_blocked": ["host-c"]},
        "submitter_urn": "urn:agent:hive",
        "head_branch": "hive/doctor-job-1"
    }));
    assert_eq!(unknown.output["decision"], "escalate");
    assert_eq!(unknown.output["rule"], "llm_suggestion_absent");
    assert!(unknown.output.get("diagnosis").is_none());
}

/// **The outward port cannot fall through to the write.** `merge-train`'s switch
/// tests `outward` before `fast_forward`, and the decision derives the two flags
/// from one value, so a `route_outward` never carries `needs_dispatch`. Both halves
/// are asserted: the flags are never both true, and an outward decision reaches the
/// outward port through the ENGINE's own evaluator.
#[test]
fn an_outward_decision_never_carries_both_flags() {
    use zeroclaw_runtime::sop::capability::TrainBucket;
    use zeroclaw_runtime::sop::capability::TrainFacts;
    use zeroclaw_runtime::sop::capability::TrainRecord;
    use zeroclaw_runtime::sop::capability::TrainTarget;
    use zeroclaw_runtime::sop::capability::merge_train_decide as train_decide;

    let sop = sop("merge-train");
    for bucket in TrainBucket::ALL {
        for target in ["git-host", "gitlab.com", "private.internal"] {
            for opt_in in [false, true] {
                let record = TrainRecord {
                    repo: "r".into(),
                    branch: "hive/x".into(),
                    bucket,
                    target: TrainTarget::parse(target),
                    sha: "abc".into(),
                    opens_mr: true,
                    ahead: 1,
                    behind: 0,
                    clobbered: 0,
                    failures: Vec::new(),
                };
                let facts = TrainFacts {
                    repo: "r".into(),
                    last_run_ago_secs: Some(200_000.0),
                    opt_in_outward_requests: opt_in,
                    ..tap::TapRecord::tap_record(TrainFacts::default(), record)
                };
                let outcome = train_decide(&facts);
                assert!(
                    !(outcome.needs_dispatch && outcome.needs_outward_send),
                    "{bucket} to {target} (opt_in={opt_in}) carries BOTH routing flags, so one \
                     ordering of the switch would decide it twice: {outcome:?}"
                );

                // The docstring's second half, asserted rather than claimed: the
                // REAL serialised outcome — the capability's own struct, through
                // serde — goes through the ENGINE's switch evaluator, and the port it
                // reaches is the one the flags name. A hand-written payload of the
                // wrong shape would pass the flag assertion and prove nothing about
                // what the decision actually emits.
                let payload = serde_json::to_value(&outcome).unwrap();
                let port = matched_port(&sop, 1, payload.clone());
                let expected: Option<&str> = match outcome.decision.kind() {
                    "route_outward" => Some("outward"),
                    "fast_forward" => Some("fast_forward"),
                    quiet @ ("defer" | "no_action" | "hold" | "escalate") => Some(quiet),
                    other => panic!("{other} is not one of this SOP's ports"),
                };
                assert_eq!(
                    port.as_deref(),
                    expected,
                    "{bucket} to {target} (opt_in={opt_in}) serialised as {payload} routed to \
                     {port:?}, not {expected:?}"
                );
                if outcome.needs_outward_send {
                    assert_eq!(
                        matched_ports(&sop, 1, payload).first().map(String::as_str),
                        Some("outward"),
                        "an outward decision must reach the outward port FIRST"
                    );
                }
            }
        }
    }
    // And the derivation is ONE place: a flag is true exactly when the decision name
    // is the one that means it. That is the invariant the SOP's routing note rests
    // on, so it is asserted rather than assumed.
    for bucket in TrainBucket::ALL {
        for target in ["git-host", "gitlab.com"] {
            for opt_in in [false, true] {
                let record = TrainRecord {
                    repo: "r".into(),
                    branch: "hive/x".into(),
                    bucket,
                    target: TrainTarget::parse(target),
                    sha: "abc".into(),
                    opens_mr: true,
                    ahead: 1,
                    behind: 0,
                    clobbered: 0,
                    failures: Vec::new(),
                };
                let facts = TrainFacts {
                    repo: "r".into(),
                    last_run_ago_secs: Some(200_000.0),
                    opt_in_outward_requests: opt_in,
                    ..tap::TapRecord::tap_record(TrainFacts::default(), record)
                };
                let outcome = train_decide(&facts);
                assert_eq!(
                    outcome.needs_dispatch,
                    outcome.decision.kind() == "fast_forward",
                    "{bucket} to {target} (opt_in={opt_in}): {}",
                    outcome.decision.kind()
                );
                assert_eq!(
                    outcome.needs_outward_send,
                    outcome.decision.kind() == "route_outward",
                    "{bucket} to {target} (opt_in={opt_in}): {}",
                    outcome.decision.kind()
                );
            }
        }
    }
}

/// A small builder so the table above reads as a record rather than as struct
/// literal noise. Local to this test file.
mod tap {
    use zeroclaw_runtime::sop::capability::{TrainFacts, TrainRecord};

    pub trait TapRecord {
        fn tap_record(self, record: TrainRecord) -> TrainFacts;
    }

    impl TapRecord for TrainFacts {
        fn tap_record(mut self, record: TrainRecord) -> TrainFacts {
            self.record = Some(record);
            self
        }
    }
}

/// **Every key a decision reads is named in that SOP's declared step-1 input.**
///
/// The two copies of the contract — the `input:` bullet in the SOP and the fields
/// of the Rust struct the capability deserialises — are written by hand and drift.
/// A key the decision reads but the contract does not declare is a payload the SOP
/// never says to send; a key the contract declares that nothing reads is a promise
/// nothing keeps. The field names are read off the struct's OWN serialization
/// rather than off a second hand-written list, so this check cannot drift the same
/// way the contract does.
#[test]
fn every_field_a_decision_reads_is_declared_in_its_step_input() {
    use zeroclaw_runtime::sop::capability::{
        FailureSignature, HostHealth, Lane, LlmSuggestion, RetryBudget, TrainBucket, TrainFacts,
        TrainRecord, TrainTarget, TriageFacts,
    };

    let triage = TriageFacts {
        base_kind: "zeroclaw".to_string(),
        signature: FailureSignature::Unknown,
        cluster_count: 1,
        loop_count: 1,
        loop_window_secs: 1.0,
        retry_budget: RetryBudget { limit: 1, used: 0 },
        lane: Lane::default(),
        hosts: HostHealth::default(),
        job_id: "j".to_string(),
        submitter_urn: "urn:agent:hive".to_string(),
        head_branch: "hive/doctor-j".to_string(),
        llm: Some(LlmSuggestion {
            action: "release_to_queue".to_string(),
            confidence: 0.9,
            diagnosis: "d".to_string(),
        }),
        approved: false,
        standing_auto_approve: false,
    };
    let triage_value = serde_json::to_value(&triage).unwrap();
    let triage_declared = declared_facts_properties("hive-doctor-triage");
    for key in triage_value.as_object().unwrap().keys() {
        assert!(
            triage_declared.contains(key),
            "hive-doctor-triage step 1 does not declare {key}, which the decision reads: {triage_declared:?}"
        );
    }

    let train = TrainFacts {
        repo: "r".to_string(),
        last_run_ago_secs: Some(1.0),
        min_interval_secs: Some(2.0),
        opt_in_outward_requests: true,
        on_push_event: true,
        record: Some(TrainRecord {
            repo: "r".to_string(),
            branch: "hive/x".to_string(),
            bucket: TrainBucket::Done,
            target: TrainTarget::parse("git-host"),
            sha: "abc".to_string(),
            opens_mr: false,
            ahead: 1,
            behind: 0,
            clobbered: 0,
            failures: vec!["x".to_string()],
        }),
    };
    let train_value = serde_json::to_value(&train).unwrap();
    let train_declared = declared_input_properties("merge-train");
    for (key, value) in train_value.as_object().unwrap() {
        if key != "record" {
            assert!(
                train_declared.contains(key),
                "merge-train step 1 does not declare {key}, which the decision reads: {train_declared:?}"
            );
            continue;
        }
        let record = value.as_object().unwrap();
        let record_schema = step(&sop("merge-train"), 1)
            .schema
            .as_ref()
            .and_then(|schema| schema.input.as_ref())
            .and_then(|declared| declared.get("properties"))
            .and_then(|declared| declared.get("record"))
            .cloned()
            .unwrap_or_else(|| panic!("merge-train step 1 declares no record"));
        let record_declared: std::collections::BTreeSet<String> = record_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("merge-train step 1 declares no record properties"))
            .keys()
            .cloned()
            .collect();
        for field in record.keys() {
            assert!(
                record_declared.contains(field),
                "merge-train step 1 does not declare record.{field}, which the decision reads: \
                 {record_declared:?}"
            );
        }
    }

    // The alias the prose advertises is declared too, or an operator who sends it
    // is sending a key the SOP never mentioned.
    assert!(
        train_declared.contains("opt_in_public_forge"),
        "the opt_in_public_forge alias must be in the declared contract: {train_declared:?}"
    );
}

/// The keys a step's declared `input:` names at the top level.
fn declared_input_properties(name: &str) -> std::collections::BTreeSet<String> {
    let declared = step(&sop(name), 1)
        .schema
        .as_ref()
        .and_then(|schema| schema.input.clone())
        .unwrap_or_else(|| panic!("SOP '{name}' step 1 declares no input contract"));
    declared
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("SOP '{name}' step 1 declares no properties"))
        .keys()
        .cloned()
        .collect()
}

/// The keys a step's declared `input:` names under the `facts` wrapper.
fn declared_facts_properties(name: &str) -> std::collections::BTreeSet<String> {
    let declared = step(&sop(name), 1)
        .schema
        .as_ref()
        .and_then(|schema| schema.input.clone())
        .expect("step 1 declares its input contract");
    let facts = declared
        .get("properties")
        .and_then(|properties| properties.get("facts"))
        .and_then(Value::as_object)
        .expect("the facts wrapper is declared");
    facts
        .get("properties")
        .and_then(Value::as_object)
        .expect("the facts object declares its fields")
        .keys()
        .cloned()
        .collect()
}

/// The escalation gate and the outward gate are different gates: an escalation is
/// something a human must read, not an outward action, and one policy for both
/// would let an outward approval stand in for having read a recorded failure.
#[test]
fn the_escalation_and_the_outward_gate_have_different_policies() {
    let sop = sop("merge-train");
    let escalation = step(&sop, 2);
    let outward = step(&sop, 3);
    assert_eq!(escalation.kind, SopStepKind::Checkpoint);
    assert_eq!(outward.kind, SopStepKind::Checkpoint);
    let escalation_policy = escalation.policy.clone().unwrap_or_default();
    let outward_policy = outward.policy.clone().unwrap_or_default();
    assert!(
        !escalation_policy.is_empty(),
        "the escalation names a policy"
    );
    assert_ne!(
        escalation_policy, outward_policy,
        "an escalation must not be gated by the outward policy"
    );
    assert!(
        !escalation_policy.contains("outward"),
        "the escalation policy is named for the escalation, not the outward path: \
         {escalation_policy}"
    );
}

/// Every step `input:` line in the shipped SOP definitions is a JSON schema the
/// operator and the loader both read. An unbalanced brace once shipped in the
/// merge-train checkpoint and no other test noticed, because the engine keeps the
/// declared text and these steps never evaluate it.
#[test]
fn every_declared_step_input_is_valid_json() {
    let mut checked = 0;
    for sop in ["hive-doctor-triage", "merge-train"] {
        let path = workspace_root()
            .join("shared/sops")
            .join(sop)
            .join("SOP.md");
        let text = std::fs::read_to_string(&path).expect("SOP.md is readable");
        for (number, line) in text.lines().enumerate() {
            let Some(declared) = line.trim_start().strip_prefix("- input: ") else {
                continue;
            };
            if !declared.starts_with("{") {
                continue;
            }
            serde_json::from_str::<serde_json::Value>(declared).unwrap_or_else(|error| {
                panic!(
                    "{}:{} declares an invalid input schema: {error}",
                    path.display(),
                    number + 1
                )
            });
            checked += 1;
        }
    }
    assert!(
        checked >= 4,
        "found only {checked} declared inputs; the scan is not reading the SOPs"
    );
}
