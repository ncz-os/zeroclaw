//! Replay of two real 2026-10-22 review histories against the deterministic
//! review-escalation decision, plus a structural check of the pilot SOP that
//! carries it.
//!
//! Two things are proven here that no unit test can prove alone:
//!
//! 1. **The SOP definition is real.** `shared/sops/review-escalation/` is loaded
//!    by the engine's own loader (`load_sops_from_directory`), not by a bespoke
//!    parser, so a syntax mistake in `SOP.md` fails this test instead of failing
//!    in production.
//! 2. **The policy behaves on real histories.** The fixtures are sanitised
//!    transcripts of the RiskyEats roundup-branch session and the zoder
//!    integration session (see each fixture's `_comment` for provenance,
//!    including the two Codex rounds that ran on a host which refused our SSH
//!    key and are therefore recorded from the operator's round summary).
//!
//! The assertions are the four the spike brief names: the SOP escalates no later
//! than the round where non-convergence first holds, never approves on a
//! failed/partial round, requires the operator gate before Codex, and approves on
//! the final Codex approve.

use std::path::{Path, PathBuf};

use zeroclaw_runtime::sop::capability::SopCapabilityRegistry;
use zeroclaw_runtime::sop::{
    Decision, FindingDisposition, ReviewHistory, ReviewRound, ReviewVerdict, ReviewerResult, Rung,
    SopExecutionMode, SopStepKind, decide, load_sops_from_directory, non_converged,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root is two levels above the crate manifest")
        .to_path_buf()
}

fn fixture(name: &str) -> ReviewHistory {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()))
}

/// The decision after each round: the history truncated to `1..=round`.
fn decisions_by_round(history: &ReviewHistory) -> Vec<Decision> {
    (1..=history.rounds.len())
        .map(|round| {
            decide(&ReviewHistory {
                rounds: history.rounds[..round].to_vec(),
                deepseek_peak: history.deepseek_peak,
            })
        })
        .collect()
}

/// A round is "unusable" exactly as the policy defines it: a failed reviewer,
/// fewer results than the panel dispatched, or a truncated record.
fn unusable(round: &ReviewRound) -> bool {
    !round.is_complete()
}

// ── the pilot SOP definition ────────────────────────────────────────────────

fn pilot_sop() -> zeroclaw_runtime::sop::Sop {
    let sops_dir = workspace_root().join("shared").join("sops");
    let sops = load_sops_from_directory(&sops_dir, SopExecutionMode::Deterministic);
    let sop = sops
        .into_iter()
        .find(|sop| sop.name == "review-escalation")
        .unwrap_or_else(|| panic!("review-escalation did not load from {}", sops_dir.display()));
    // The loader already ran the builtin-registry validation; run it again so a
    // capability id this spike added is proven to be registered, not merely
    // tolerated.
    SopCapabilityRegistry::with_builtins()
        .validate_sop(&sop)
        .expect("the pilot SOP must validate against the builtin capability registry");
    sop
}

#[test]
fn pilot_sop_loads_and_decides_before_anything_else() {
    let sop = pilot_sop();
    assert!(
        sop.deterministic,
        "the decision layer must not round-trip through a model"
    );
    assert_eq!(sop.steps.len(), 8);

    let decide_step = &sop.steps[0];
    assert_eq!(decide_step.kind, SopStepKind::Capability);
    assert_eq!(
        decide_step.capability.as_deref(),
        Some("review.decide"),
        "the decision must be the deterministic capability, not a model step"
    );
    assert!(
        decide_step
            .schema
            .as_ref()
            .and_then(|s| s.output.as_ref())
            .is_some(),
        "the decision step must declare an output contract, so an unrepresentable \
         decision fails the step instead of routing somewhere arbitrary"
    );

    // The single `llm.generate` step summarises; it does not decide, and the
    // only route into it is an already-made approve decision.
    let llm_steps: Vec<_> = sop
        .steps
        .iter()
        .filter(|step| step.capability.as_deref() == Some("llm.generate"))
        .collect();
    assert_eq!(
        llm_steps.len(),
        1,
        "one summariser, not a model in the loop"
    );
    assert_eq!(llm_steps[0].number, 7);

    // The final step records the decision through MNEMOS.
    let record = sop.steps.iter().find(|step| step.number == 8).unwrap();
    assert_eq!(record.capability.as_deref(), Some("mnemos.store"));
    assert!(record.routing.terminal, "the recording step ends the run");
}

#[test]
fn pilot_sop_gates_codex_behind_an_operator_checkpoint() {
    let sop = pilot_sop();
    let decide_step = &sop.steps[0];
    let ports: Vec<_> = decide_step.routing.switch.iter().collect();
    let names: Vec<&str> = ports.iter().map(|port| port.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "escalate_to_codex",
            "escalate",
            "ask_operator",
            "approve",
            "next_round",
            "unroutable",
        ],
        "the gate port must be evaluated before the generic escalate port, or an \
         escalation to Codex would dispatch without the operator"
    );

    let gate_port = ports[0];
    assert_eq!(
        gate_port.when.as_deref(),
        Some("$.steps.1.requires_gate == \"true\""),
        "the gate port keys off the decision's own requires_gate output, not off \
         prose an authoring surface could reorder"
    );
    let gate_step_number = gate_port.goto.expect("the gate port needs a target");
    let gate_step = sop
        .steps
        .iter()
        .find(|step| step.number == gate_step_number)
        .expect("the gate port must target a step of this SOP");
    assert_eq!(
        gate_step.kind,
        SopStepKind::Checkpoint,
        "step {gate_step_number} must be a checkpoint: it pauses for a human"
    );
    assert!(
        gate_step.policy.is_some(),
        "step {gate_step_number} must name an approval policy, so a named-but-missing \
         policy fails closed instead of clearing on one approval"
    );
    assert!(
        gate_step.gate_prompt.is_some(),
        "the approver must be told what they are approving"
    );

    // The catch-all port is last and has no guard: an unroutable decision is
    // recorded or fails the run, never silently completed as if approved.
    let catch_all = ports.last().unwrap();
    assert!(catch_all.when.is_none());
    assert_eq!(catch_all.name, "unroutable");
}

#[test]
fn every_execute_step_has_an_owner_and_the_round_steps_loop_back() {
    let sop = pilot_sop();
    assert!(
        sop.agent.is_some(),
        "the SOP declares its owning agent for the round steps"
    );
    for step in &sop.steps {
        if step.kind == SopStepKind::Execute {
            assert!(
                step.effective_agent(sop.agent.as_deref()).is_some(),
                "step {} runs without an owner",
                step.number
            );
        }
    }
    for number in [2, 4, 5] {
        let step = sop.steps.iter().find(|step| step.number == number).unwrap();
        assert_eq!(
            step.routing.next,
            Some(1),
            "round step {number} must return to the decision step"
        );
    }
}

// ── replay: RiskyEats roundup branch, 2026-10-22 ────────────────────────────

const RISKYEATS: &str = "review_replay_riskyeats_20261022.json";
const ZODER: &str = "review_replay_zoder_20261022.json";

#[test]
fn riskyeats_replay_escalates_no_later_than_non_convergence() {
    let history = fixture(RISKYEATS);
    assert_eq!(history.rounds.len(), 6, "six rounds were run on 2026-10-22");

    let decisions = decisions_by_round(&history);
    let first_escalation = decisions
        .iter()
        .position(|decision| matches!(decision, Decision::Escalate { .. }))
        .map(|index| index + 1);
    let first_non_convergence = (1..=history.rounds.len())
        .find(|round| non_converged(&history.rounds[..*round]))
        .expect("the RiskyEats history does reach non-convergence");

    assert_eq!(
        first_non_convergence, 5,
        "rounds 3-5 are the three-consecutive-new-blocking-findings window"
    );
    let first_escalation = first_escalation.unwrap_or_else(|| {
        panic!("the SOP never escalated a rung across the RiskyEats history: {decisions:?}")
    });
    assert!(
        first_escalation <= first_non_convergence,
        "escalated at round {first_escalation}, but non-convergence already held at \
         round {first_non_convergence}: {decisions:?}"
    );
    // Round 1 and 2 each lost a reviewer, which is the cheaper escalation: the
    // ladder's own "two failed rounds on a rung" rule fires first.
    assert!(
        matches!(
            decisions[1],
            Decision::Escalate {
                rung: Rung::Flash,
                ..
            }
        ),
        "two failed rounds on the local rung must escalate one rung: {:?}",
        decisions[1]
    );
    assert!(
        matches!(decisions[4], Decision::Escalate { rung: Rung::M3, .. }),
        "round 5 is the non-convergence round: {:?}",
        decisions[4]
    );
    // The per-round outcomes, pinned: this is the replay table the spike report
    // quotes, so a policy change that moves a decision fails here.
    assert!(
        matches!(
            decisions[0],
            Decision::NextRound {
                rung: Rung::Local,
                ..
            }
        ),
        "round 1 lost a reviewer: one more round on the same rung: {:?}",
        decisions[0]
    );
    for (index, decision) in decisions.iter().enumerate().take(4).skip(2) {
        assert!(
            matches!(
                decision,
                Decision::NextRound {
                    rung: Rung::Flash,
                    ..
                }
            ),
            "round {} is a complete flash round that did not converge yet: {decision:?}",
            index + 1
        );
    }
    assert_eq!(decisions[5], Decision::Approve);
}

#[test]
fn riskyeats_replay_never_approves_a_failed_or_partial_round() {
    let history = fixture(RISKYEATS);
    for (index, round) in history.rounds.iter().enumerate() {
        let decision = decide(&ReviewHistory {
            rounds: history.rounds[..=index].to_vec(),
            deepseek_peak: history.deepseek_peak,
        });
        if unusable(round) {
            assert!(
                !matches!(decision, Decision::Approve),
                "round {} was {round:?} and must not approve: {decision:?}",
                index + 1
            );
        }
    }
    // Rounds 1 and 2 really are the unusable ones in this history; if the
    // fixture ever stops carrying that, the assertion above would go vacuous.
    assert!(unusable(&history.rounds[0]) && unusable(&history.rounds[1]));
    assert!(
        history.rounds[2..].iter().all(ReviewRound::is_complete),
        "rounds 3-6 returned every reviewer they dispatched"
    );
}

#[test]
fn riskyeats_replay_approves_on_the_final_codex_round() {
    let history = fixture(RISKYEATS);
    let last = history.rounds.last().unwrap();
    assert_eq!(
        last.rung,
        Rung::Codex,
        "the last round was the Codex approve"
    );
    assert_eq!(
        last.reviewers[0].resolved_family(),
        Some(zeroclaw_runtime::sop::ModelFamily::OpenAiCodex)
    );
    assert_eq!(
        decide(&history),
        Decision::Approve,
        "a Codex approve reached by escalation is the approval case"
    );
}

#[test]
fn no_replay_decision_dispatches_codex_without_the_gate() {
    for (name, fixture_name) in [("riskyeats", RISKYEATS), ("zoder", ZODER)] {
        let history = fixture(fixture_name);
        for (index, decision) in decisions_by_round(&history).iter().enumerate() {
            if let Decision::NextRound { panel, .. } = decision {
                assert!(
                    !panel.iter().any(|model| model == "gpt-6-sol"),
                    "{name} round {}: a next_round decision dispatched codex directly: \
                     {decision:?}",
                    index + 1
                );
            }
        }
    }
}

/// An escalation that reaches Codex must carry the gate flag the SOP's first
/// switch port keys off. No recorded history happens to escalate two rungs in a
/// row, so the gate is proven on the decision the SOP itself would emit.
#[test]
fn an_escalation_to_codex_carries_requires_gate() {
    let mut rounds = Vec::new();
    for index in 0..3 {
        rounds.push(ReviewRound {
            rung: Rung::M3,
            requested: 1,
            truncated: false,
            reviewers: vec![ReviewerResult {
                model: "MiniMax-M3".to_string(),
                family: None,
                verdict: ReviewVerdict::RequestChanges,
                findings: vec![zeroclaw_runtime::sop::ReviewFinding {
                    severity: "critical".to_string(),
                    title: format!("claim {index}"),
                    disposition: FindingDisposition::Disproved,
                }],
            }],
        });
    }
    let decision = decide(&ReviewHistory {
        rounds,
        deepseek_peak: false,
    });
    assert_eq!(
        decision,
        Decision::Escalate {
            rung: Rung::Codex,
            requires_gate: true
        },
        "reaching codex must raise the gate the SOP routes through its checkpoint"
    );
}

// ── replay: zoder integration, 2026-10-22 ───────────────────────────────────

#[test]
fn zoder_replay_approves_on_the_final_codex_round() {
    let history = fixture(ZODER);
    assert_eq!(
        history.rounds.len(),
        3,
        "three rounds were run on 2026-10-22"
    );
    let decisions = decisions_by_round(&history);

    assert!(
        matches!(
            decisions[0],
            Decision::NextRound {
                rung: Rung::Flash,
                ..
            }
        ),
        "round 1 was three request_changes rounds of disproved findings, not an \
         approval and not non-convergence: {:?}",
        decisions[0]
    );
    assert!(
        !matches!(decisions[1], Decision::Approve),
        "the Codex request_changes round (sandbox gate) must not approve: {:?}",
        decisions[1]
    );
    assert!(
        matches!(decisions[1], Decision::AskOperator { .. }),
        "the top of the ladder asks the operator rather than looping: {:?}",
        decisions[1]
    );
    assert_eq!(
        decide(&history),
        Decision::Approve,
        "the final Codex approve is the approval"
    );
}

#[test]
fn zoder_replay_never_approves_a_failed_or_partial_round() {
    let history = fixture(ZODER);
    for (index, round) in history.rounds.iter().enumerate() {
        let decision = decide(&ReviewHistory {
            rounds: history.rounds[..=index].to_vec(),
            deepseek_peak: history.deepseek_peak,
        });
        if unusable(round) {
            assert!(
                !matches!(decision, Decision::Approve),
                "round {} must not approve: {decision:?}",
                index + 1
            );
        }
    }
    assert!(
        history.rounds.iter().all(ReviewRound::is_complete),
        "every zoder round returned the panel it dispatched"
    );
}

#[test]
fn neither_history_reaches_non_convergence_before_an_escalation_was_warranted() {
    // The zoder session never accumulated three complete rounds of new blocking
    // findings, so the policy had no non-convergence evidence: it kept the run on
    // its rung and the operator escalated to Codex. That is the honest replay
    // outcome and the reason the escalation rule is a floor, not a trigger.
    let history = fixture(ZODER);
    let decisions = decisions_by_round(&history);
    let first_non_convergence =
        (1..=history.rounds.len()).find(|round| non_converged(&history.rounds[..*round]));
    assert_eq!(
        first_non_convergence, None,
        "three rounds are not a non-convergence window: {decisions:?}"
    );
}

/// The guards in the pilot SOP are evaluated by the ENGINE's condition
/// evaluator, not by a reimplementation of it: a guard that silently stopped
/// matching would route an escalation to Codex past the operator gate, or route
/// every decision into the catch-all.
///
/// `requires_gate` is a JSON boolean and the guard compares it to the string
/// `"true"`. That is deliberate and it works: `condition::value_as_string`
/// renders a bool as `"true"` and `compare_values` strips the comparand's quotes
/// before comparing. Pinned here so the coupling is proven, not assumed.
#[test]
fn the_pilot_switch_guards_route_every_decision_to_its_port() {
    use zeroclaw_runtime::sop::condition::evaluate_condition;
    use zeroclaw_runtime::sop::rundata::RunData;

    let sop = pilot_sop();
    let ports = &sop.steps[0].routing.switch;
    let round_that_raises_new_blocking = |rung: Rung| ReviewRound {
        rung,
        requested: 1,
        truncated: false,
        reviewers: vec![ReviewerResult {
            model: "MiniMax-M3".to_string(),
            family: None,
            verdict: ReviewVerdict::RequestChanges,
            findings: vec![zeroclaw_runtime::sop::ReviewFinding {
                severity: "critical".to_string(),
                title: "claim".to_string(),
                disposition: FindingDisposition::Disproved,
            }],
        }],
    };

    let cases: Vec<(Decision, &str)> = vec![
        (
            Decision::Escalate {
                rung: Rung::Codex,
                requires_gate: true,
            },
            "escalate_to_codex",
        ),
        (
            Decision::Escalate {
                rung: Rung::M3,
                requires_gate: false,
            },
            "escalate",
        ),
        (
            Decision::NextRound {
                rung: Rung::Flash,
                panel: vec!["MiniMax-M3.1-Flash-Preview".to_string()],
            },
            "next_round",
        ),
        (Decision::Approve, "approve"),
        (
            Decision::AskOperator {
                reason: "top of the ladder".to_string(),
            },
            "ask_operator",
        ),
    ];

    for (decision, expected_port) in cases {
        // The payload is what the engine builds: `{"steps": {"<n>": <output>}}`.
        let output = serde_json::to_value(&decision).unwrap();
        let payload = RunData {
            outputs: std::collections::BTreeMap::from([(1u32, output)]),
            ..RunData::default()
        }
        .to_payload();
        let payload = serde_json::to_string(&payload).unwrap();
        let matched = ports.iter().find(|port| match port.when.as_deref() {
            Some(when) => evaluate_condition(when, Some(&payload)),
            None => true,
        });
        assert_eq!(
            matched.map(|port| port.name.as_str()),
            Some(expected_port),
            "decision {decision:?} routed to the wrong port"
        );
    }

    // And the three-round window that produces a Codex escalation really does
    // produce one, so the gate port is reachable rather than decorative.
    let mut history = ReviewHistory {
        rounds: vec![
            round_that_raises_new_blocking(Rung::Local),
            round_that_raises_new_blocking(Rung::Flash),
            round_that_raises_new_blocking(Rung::M3),
        ],
        deepseek_peak: false,
    };
    // The claims must be distinct to be "new", and each predecessor resolved.
    for (index, round) in history.rounds.iter_mut().enumerate() {
        round.reviewers[0].findings[0].title = format!("claim {index}");
        round.reviewers[0].findings[0].disposition = FindingDisposition::Disproved;
    }
    assert_eq!(
        decide(&history),
        Decision::Escalate {
            rung: Rung::Codex,
            requires_gate: true
        }
    );

    // Nothing but the catch-all may match a payload whose decision is unknown.
    let bogus = serde_json::json!({"steps": {"1": {"decision": "invented", "rung": "local"}}});
    let bogus = bogus.to_string();
    assert_eq!(
        ports
            .iter()
            .filter(|port| match port.when.as_deref() {
                Some(when) => evaluate_condition(when, Some(&bogus)),
                None => true,
            })
            .map(|port| port.name.as_str())
            .collect::<Vec<_>>(),
        vec!["unroutable"]
    );
}

// ── the policy the replays above rest on ───────────────────────────────────

#[test]
fn the_replay_uses_the_declared_blocking_severities() {
    let history = fixture(RISKYEATS);
    let finding = history.rounds[2].reviewers[1].findings[1].clone();
    assert_eq!(finding.severity, "low");
    assert!(
        !finding.is_blocking(),
        "a low finding is recorded but never holds a run open"
    );
    assert!(history.rounds[2].reviewers[0].findings[0].is_blocking());
}
