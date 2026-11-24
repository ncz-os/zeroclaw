use serde_json::Value;

mod bridge;
mod builtins;
mod credential;
mod fleet_hygiene;
mod forge_comment;
mod hive;
mod hive_doctor_triage;
mod hive_intake;
mod llm_generate;
mod merge_train;
mod mnemos;
mod outward_send;
mod registry;
mod review_decide;
mod riskyeats_editorial;
mod types;

pub use credential::BearerCredentialRef;
pub use fleet_hygiene::{
    FleetHygieneDecideCapability, HostReport, HygieneAction, HygieneDecision, LeakedProcess,
    Severity, ZoderUpdateStatus,
};
pub(crate) use forge_comment::resolve_forge_comment_target;
pub use forge_comment::{ChannelForgeAdapter, ForgeCommentAdapter, ForgeCommentCapability};
pub use hive::{
    HiveBusAdapter, HiveJobCreateCapability, HiveJobRequest, HiveJobStatus,
    HiveJobStatusCapability, HttpHiveBusAdapter,
};
pub use hive_doctor_triage::HiveDoctorTriageDecideCapability;
pub use hive_doctor_triage::{
    FailureSignature, HostHealth, Lane, LlmSuggestion, RetryBudget, TriageAction, TriageDecision,
    TriageFacts, TriageOutcome, TriageRule, decide as triage_decide,
};
pub use hive_intake::{
    ClauseFindings, GIT_SAFETY_CLAUSES, HiveIntakeDecideCapability, IntakeDecision, JobRequest,
    UtcNow,
};
pub use llm_generate::{LlmGenerateAdapter, LlmGenerateCapability, ProviderLlmAdapter};
pub use merge_train::{
    MergeTrainDecideCapability, TrainBucket, TrainDecision, TrainFacts, TrainOutcome, TrainRecord,
    TrainTarget, decide as merge_train_decide,
};
pub use mnemos::{HttpMnemosAdapter, MnemosAdapter, MnemosMemory, MnemosStoreCapability};
pub use outward_send::{
    AttributionScanResult, OutwardAction, OutwardDecision, OutwardRequest,
    OutwardSendDecideCapability, RateEvidence, SecretGateResult, SoakEvidence,
};
pub use registry::SopCapabilityRegistry;
pub use review_decide::{
    Decision, FindingDisposition, ModelFamily, ReviewDecideCapability, ReviewFinding,
    ReviewHistory, ReviewRound, ReviewVerdict, ReviewerResult, Rung, decide, non_converged,
};
pub use riskyeats_editorial::{
    CandidateItem, CardVenue, EditorialDecision, EvidenceRow, ItemKind,
    RiskyEatsEditorialDecideCapability, RoundupSource, ShareCard, VenueSeverity,
};
pub use types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

// The bare name `decide` belongs to `review::decide`, which was the first decision
// function exported here. Every other decision function is exported under a
// qualified name (`triage_decide`, `merge_train_decide`), because two functions
// called `decide` in one namespace cannot both be imported and the resulting
// compile error points at a function of the wrong module.

/// Why a step had no single source to read, so the error names the actual
/// problem instead of a generic "missing".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceError {
    /// Neither plane carried anything.
    Absent,
    /// Both did. Deciding over a merge nobody authored is exactly the guess
    /// these capabilities exist to avoid, so it is refused rather than resolved.
    Ambiguous,
}

impl SourceError {
    pub(super) fn message(self, capability: &str, what: &str, read_hint: &str) -> String {
        match self {
            Self::Absent => {
                format!("{capability}: no {what} — {read_hint}")
            }
            Self::Ambiguous => format!(
                "{capability}: the {what} is set both in the step's `with` and in the run payload; \
                 the decision must read exactly one"
            ),
        }
    }
}

/// The one object a decision step reads: the authored `with` plane, or the
/// piped payload, never both and never neither.
///
/// Shared by all four decisions so the "exactly one source" rule is written once.
/// Without it each resolver grows its own reading of what counts as an authored
/// plane, and they drift — which is exactly how `fleet_hygiene` came to look for
/// a `report` key the trigger payload does not carry.
///
/// An authored plane is any key OTHER than the `input` frame the engine adds, so
/// a `with: {}` step is payload-only and a `with: {...}` step is authored-only.
pub(super) fn single_source(input: &Value) -> Result<Value, SourceError> {
    let piped = input.get("input").filter(|value| value.is_object());
    let authored = input
        .as_object()
        .filter(|map| map.keys().any(|key| key != "input"))
        .map(|map| Value::Object(map.clone()));
    match (authored, piped) {
        (Some(_), Some(_)) => Err(SourceError::Ambiguous),
        (Some(authored), None) => Ok(authored),
        (None, Some(piped)) => Ok(piped.clone()),
        (None, None) => Err(SourceError::Absent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The payload shape each decision actually receives, pinned in one place.
    ///
    /// This exists because `fleet_hygiene` once looked for a `report` key the
    /// trigger payload does not carry, and its own tests still passed: they fed
    /// it the shape its code expected rather than the shape the engine sends.
    /// The engine hands a decision the trigger event **verbatim** at step 1
    /// (`step_input_value`), so a decision either takes the payload AS the
    /// record, or names the wrapper key its record really sits under. Both are
    /// fine; reading the wrong one is not.
    #[test]
    fn every_decision_resolves_the_shape_the_engine_actually_sends() {
        // fleet_hygiene: the report IS the payload. No wrapper.
        let report = json!({"host": "host_a", "disk_used_fraction": 0.9});
        let out = super::fleet_hygiene::FleetHygieneDecideCapability
            .execute(
                super::types::CapabilityContext {
                    run_id: "r".into(),
                    sop_name: "s".into(),
                    step_number: 1,
                    sop_location: None,
                },
                json!({"input": report.clone()}),
            )
            .unwrap();
        assert!(out.success, "a bare host report must resolve: {out:?}");
        assert_eq!(out.output["host"], "host_a");
        assert_eq!(out.output["actions"][0]["action"], "alert_operator");

        // A wrapper it does not carry is not silently tolerated.
        let wrapped = super::fleet_hygiene::FleetHygieneDecideCapability
            .execute(
                super::types::CapabilityContext {
                    run_id: "r".into(),
                    sop_name: "s".into(),
                    step_number: 1,
                    sop_location: None,
                },
                json!({"input": {"report": report}}),
            )
            .unwrap();
        assert!(
            !wrapped.success,
            "a report with no `host` field is malformed, not a wrapper the resolver unwraps"
        );

        // hive_intake and riskyeats wrap, and the wrapper key is named.
        let ctx = || super::types::CapabilityContext {
            run_id: "r".into(),
            sop_name: "s".into(),
            step_number: 1,
            sop_location: None,
        };
        let intake = super::hive_intake::HiveIntakeDecideCapability.execute(
            ctx(),
            json!({
                "input": {
                    "job": {"kind": "code-edit", "clauses": super::hive_intake::ClauseFindings::all()},
                    "now": {"weekday": 3, "hour": 12}
                }
            }),
        )
        .unwrap();
        assert!(intake.success, "{intake:?}");
        assert_eq!(intake.output["decision"], "accept");

        let editorial = super::riskyeats_editorial::RiskyEatsEditorialDecideCapability
            .execute(
                ctx(),
                json!({
                    "input": {
                        "item": {
                            "kind": "closure",
                            "venue": "The Diner",
                            "evidence": [
                                {"venue": "The Diner", "official": true},
                                {"venue": "The Diner", "official": true}
                            ]
                        }
                    }
                }),
            )
            .unwrap();
        assert!(editorial.success, "{editorial:?}");
        assert_eq!(editorial.output["decision"], "publish_closure");

        // outward_send takes the request AS the payload. It is also the one
        // decision whose missing fields are load-bearing: with no recorded
        // secret-gate result the default is an unadjudicated finding, so the
        // request escalates rather than sending. A clean gate is what sends.
        let outward = super::outward_send::OutwardSendDecideCapability
            .execute(
                ctx(),
                json!({
                    "input": {
                        "kind": "issue",
                        "secret_gate": "clean",
                        "attribution_scan": "clean",
                        "approved": true
                    }
                }),
            )
            .unwrap();
        assert!(outward.success, "{outward:?}");
        assert_eq!(outward.output["decision"], "send");
    }

    /// Both-planes-set is refused with a message that names the ambiguity, and
    /// neither-planes-set is refused with a different one. The two failures are
    /// different problems and must not share a string.
    #[test]
    fn the_two_source_failures_are_distinguishable() {
        let absent = SourceError::Absent.message("c.decide", "record", "pipe it");
        let ambiguous = SourceError::Ambiguous.message("c.decide", "record", "pipe it");
        assert_ne!(absent, ambiguous);
        assert!(absent.contains("no record"));
        assert!(ambiguous.contains("exactly one"));
    }

    /// A `with: {}` step is payload-only: an empty authored plane is not a
    /// second source, so it does not make the step ambiguous.
    #[test]
    fn an_empty_authored_plane_is_not_a_second_source() {
        assert!(
            single_source(&json!({"input": {"host": "a"}})).is_ok(),
            "an empty authored plane plus a payload is the normal shape"
        );
    }
}
