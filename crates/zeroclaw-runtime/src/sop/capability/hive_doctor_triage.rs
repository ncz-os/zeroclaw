//! `hive_doctor_triage.decide` — the deterministic decision for what the Hive
//! doctor must do about a failed job or a failed cluster.
//!
//! The doctor already computes every fact this decision needs: a failure
//! signature class (its known-signature bypass, its DLQ transient regex, its
//! unschedulable decline-reason prefixes), the cluster count, the loop count, the
//! retry budget, the job's owner/project and the fleet's restart allowlist. What
//! it does today is hand the *action* to a model — and the model's answer is
//! executed by hardcoded playbooks, one of which (`cancel_jobs`) hard-deletes up
//! to 20 jobs plus their children at any confidence. This module is the decision
//! that replaces that: the model may write a diagnosis, and nothing else.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! Rules are evaluated in this order, and the order is the policy:
//!
//! 1. **A protected owner/project lane is never touched.** Another orchestrator
//!    asked for its jobs to be *reported*, not remediated. Whatever the failure
//!    looks like — known signature, transient, anything — the decision is
//!    `escalate` and no executor action is emitted. This is checked **first**,
//!    because a lane the doctor was told not to touch is not the doctor's to
//!    decide about on the strength of a classifier.
//! 2. **A loop escalates.** [`LOOP_ESCALATE_THRESHOLD`] doctor cycles inside the
//!    loop window means a broken worker is reclaiming the job; every automatic
//!    action available here would perpetuate the loop, so there is `escalate`
//!    and nothing else.
//! 3. **A known signature has a fixed action.** The signature's action is taken
//!    verbatim. No model call, no confidence, no variation.
//! 4. **An unschedulable job escalates.** The submitter has to create the branch
//!    or map the repo; no retry and no purge fixes that.
//! 5. **A transient failure is resubmitted within its retry budget.** Budget
//!    spent is not a free pass to purge anything: it routes to the model branch
//!    below with the *transient* allowlist.
//! 6. **Otherwise the model may propose an action, under two conditions**: the
//!    action must be in the allowlist **for that signature class**, and its
//!    confidence must be at least [`LLM_ACTION_MIN_CONFIDENCE`]. Anything else
//!    — no suggestion, an unknown action name, a class that does not allow it, a
//!    confidence below the floor — is `escalate`. The diagnosis text is kept in
//!    every one of those cases, because the operator is the one who needs it.
//!
//! Two invariants hold across all of it:
//!
//! - **No signature class's allowlist contains a destructive action.** A model
//!   therefore cannot reach a purge or a restart at any confidence, including
//!   1.0. [`LLM_ACTION_ALLOWLIST`] is checked against
//!   [`TriageAction::is_destructive`] by a test that enumerates it.
//! - **Any action that IS destructive waits for an operator.** `cancel_jobs`,
//!   `dlq_remove`, `restart_service` and delegated fixes set `requires_approval`,
//!   which routes to a checkpoint. Payload flags never remove the wait; the broker and executor
//!   validate approvals at their own boundaries.
//!
//! ## Determinism
//!
//! No clock, no I/O, no randomness. The model appears only as a recorded
//! [`LlmSuggestion`] field in the facts: by the time this function runs, the
//! suggestion is a string and a number, exactly like every other input.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// Doctor cycles inside the loop window at which the job escalates. The doctor
/// counts the number of times it has been handed the same job id; three means a
/// worker is putting it straight back.
pub const LOOP_ESCALATE_THRESHOLD: u32 = 3;

/// The confidence floor for a model-proposed action to be accepted at all.
pub const LLM_ACTION_MIN_CONFIDENCE: f64 = 0.7;

/// The most jobs one bulk action may name, whatever the caller asked for. The
/// doctor's `cancel_jobs` hard-deleted up to 20 jobs plus their children; the
/// decision refuses to raise that ceiling even when a signature or a model asks.
pub const MAX_BULK_JOBS: u32 = 20;

/// The worker kinds a released job may be handed to. `doctor` is deliberately
/// absent: a job the doctor can re-claim is a loop, which rule 2 escalates.
pub const RELEASABLE_KINDS: &[&str] = &["zeroclaw", "opencode", "zoder", "claude"];

/// The signature classes the model is allowed to act within, and what it is
/// allowed to propose in each.
///
/// Both model-eligible classes permit only release. Free-form fix text can
/// instruct privileged operations, so it must never become unattended work.
pub const LLM_ACTION_ALLOWLIST: &[(&str, &[&str])] = &[
    ("unknown", &["release_to_queue"]),
    ("transient", &["release_to_queue"]),
];

/// The action a triage decision asks the executor to carry out.
///
/// The set is closed. `RestartService` and `DlqRemove` name their target so the
/// approval prompt can show the operator exactly what is about to happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TriageAction {
    /// Put the job back on the queue, optionally restricted to these worker
    /// kinds.
    ReleaseToQueue { release_eligible_kinds: Vec<String> },
    /// Requeue a bounded number of failed jobs of this base kind.
    ResubmitJobs { base_kind: String, max: u32 },
    /// Restart one allowlisted service on one allowlisted host.
    RestartService { host: String, service: String },
    /// Purge a bounded number of failed jobs of this base kind.
    CancelJobs { base_kind: String, max: u32 },
    /// Purge one dead-letter job.
    DlqRemove { job_id: String },
    /// Dispatch a code fix as a Hive job.
    DispatchCodexFix { task: String },
    /// Do nothing and close the triage.
    NoAction,
}

impl TriageAction {
    /// Every action, so a parse and the tests can enumerate them.
    ///
    /// FOR LABEL ENUMERATION ONLY. The payloads are placeholders — an empty kind
    /// list, `max: 0` — because nothing here constructs an action from `ALL`;
    /// `parse` maps over `label()` alone. Reading one of these as a usable action
    /// would produce an empty release or a zero-cap bulk cancel.
    pub const ALL: [TriageAction; 7] = [
        TriageAction::ReleaseToQueue {
            release_eligible_kinds: Vec::new(),
        },
        TriageAction::ResubmitJobs {
            base_kind: String::new(),
            max: 0,
        },
        TriageAction::RestartService {
            host: String::new(),
            service: String::new(),
        },
        TriageAction::CancelJobs {
            base_kind: String::new(),
            max: 0,
        },
        TriageAction::DlqRemove {
            job_id: String::new(),
        },
        TriageAction::DispatchCodexFix {
            task: String::new(),
        },
        TriageAction::NoAction,
    ];

    /// The wire name. Also the name the allowlist is written in, so the two
    /// cannot drift: the table above stores strings, and this is what a parse
    /// compares them against.
    pub fn label(&self) -> &'static str {
        match self {
            TriageAction::ReleaseToQueue { .. } => "release_to_queue",
            TriageAction::ResubmitJobs { .. } => "resubmit_jobs",
            TriageAction::RestartService { .. } => "restart_service",
            TriageAction::CancelJobs { .. } => "cancel_jobs",
            TriageAction::DlqRemove { .. } => "dlq_remove",
            TriageAction::DispatchCodexFix { .. } => "dispatch_codex_fix",
            TriageAction::NoAction => "no_action",
        }
    }

    /// Parse a wire name. An unrecognised name is `None`, never a default: the
    /// caller escalates rather than substituting an action the model did not ask
    /// for.
    pub fn parse(kind: &str) -> Option<&'static str> {
        TriageAction::ALL
            .iter()
            .map(TriageAction::label)
            .find(|label| *label == kind.trim())
    }

    /// Whether performing this action destroys something: a purged row, or a
    /// running service on a fleet host. Only destructive actions wait for the
    /// operator approval step.
    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            TriageAction::RestartService { .. }
                | TriageAction::CancelJobs { .. }
                | TriageAction::DlqRemove { .. }
                | TriageAction::DispatchCodexFix { .. }
        )
    }

    /// The host this action would touch, when it touches one. Only
    /// `restart_service` does, so this is the only hook the host allowlist needs.
    pub fn target_host(&self) -> Option<&str> {
        match self {
            TriageAction::RestartService { host, .. } => Some(host.as_str()),
            _ => None,
        }
    }

    /// Whether the executor is invoked at all. `no_action` is the one action that
    /// needs nobody to run anything.
    pub fn needs_executor(&self) -> bool {
        !matches!(self, TriageAction::NoAction)
    }

    /// The action with the doctor's rails applied, whatever a signature or a model
    /// asked for:
    ///
    /// - a bulk cap is clamped to [`MAX_BULK_JOBS`];
    /// - release kinds outside [`RELEASABLE_KINDS`] are dropped, and `doctor` is
    ///   not among them.
    ///
    /// Applied to *every* action, not only a model's, because a configured known
    /// signature is operator configuration and not a licence to delete the fleet.
    pub fn railed(&self) -> TriageAction {
        match self {
            TriageAction::ReleaseToQueue {
                release_eligible_kinds,
            } => TriageAction::ReleaseToQueue {
                release_eligible_kinds: release_eligible_kinds
                    .iter()
                    .map(|kind| kind.trim())
                    .filter(|kind| RELEASABLE_KINDS.contains(kind))
                    .map(str::to_string)
                    .collect(),
            },
            TriageAction::ResubmitJobs { base_kind, max } => TriageAction::ResubmitJobs {
                base_kind: base_kind.clone(),
                max: (*max).min(MAX_BULK_JOBS),
            },
            TriageAction::CancelJobs { base_kind, max } => TriageAction::CancelJobs {
                base_kind: base_kind.clone(),
                max: (*max).min(MAX_BULK_JOBS),
            },
            other => other.clone(),
        }
    }
}

/// The failure signature class, as the doctor's existing classifiers report it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum FailureSignature {
    /// A known signature matched, and the operator has fixed the action for it.
    Known { name: String, action: TriageAction },
    /// The transient/infra class: timeouts, OOM, rate limits, 5xx.
    Transient,
    /// Permanently unschedulable: the submitter has to create the branch or map
    /// the repo.
    Unschedulable { decline_reason: String },
    /// Nothing matched.
    ///
    /// The default, and the fail-closed one: an absent signature record is an
    /// unclassified failure, which is exactly what the model branch and then the
    /// operator are for. It is not an invitation to guess.
    #[default]
    Unknown,
}

impl FailureSignature {
    /// The key this class is listed under in [`LLM_ACTION_ALLOWLIST`].
    pub fn allowlist_key(&self) -> &'static str {
        match self {
            FailureSignature::Known { .. } => "known",
            FailureSignature::Transient => "transient",
            FailureSignature::Unschedulable { .. } => "unschedulable",
            FailureSignature::Unknown => "unknown",
        }
    }

    /// Whether the model gets a turn for this class at all. A class with a fixed
    /// action, or one that escalates outright, is never the model's to decide.
    pub fn consults_model(&self) -> bool {
        matches!(
            self,
            FailureSignature::Unknown | FailureSignature::Transient
        )
    }
}

/// The retry budget the job has left.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryBudget {
    /// Retries the job's policy allows in total.
    pub limit: u32,
    /// Retries already spent.
    pub used: u32,
}

impl RetryBudget {
    /// Retries left. Saturating, so a record that claims more uses than the limit
    /// reads as spent rather than wrapping.
    pub fn remaining(&self) -> u32 {
        self.limit.saturating_sub(self.used)
    }

    /// Whether the budget is spent. A **zero limit is spent**: no retries
    /// allowed means no retries left, and reading it the other way would let a
    /// policy that forbids retries resubmit anyway.
    pub fn exhausted(&self) -> bool {
        self.remaining() == 0
    }
}

/// Who the job belongs to, and whether the doctor may act on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lane {
    pub owner: String,
    pub project: String,
    /// True when the owner asked for these jobs to be reported, not remediated.
    pub protected: bool,
}

/// The fleet's restart allowlist, as recorded by the doctor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHealth {
    /// Hosts the doctor may restart services on. An empty list means no host, so
    /// an absent record can never widen the blast radius.
    #[serde(default)]
    pub restart_allowed: Vec<String>,
    /// Hosts the doctor must never restart, whatever the allowlist says.
    #[serde(default)]
    pub restart_blocked: Vec<String>,
}

impl HostHealth {
    /// Whether a restart of this service on this host is permitted at all.
    ///
    /// The blocklist wins over the allowlist, which is the shape of the doctor's
    /// `RESTART_BLOCKED_HOSTS`: a host can be in both (that is what a stale
    /// allowlist looks like) and must not be restarted. The name is the doctor's
    /// target host; this is where the prompt offering `host_e` as a restart
    /// target while `FLEET_HOSTS` did not list it gets stopped — a host that is
    /// not in the allowlist is refused, not treated as unknown-and-therefore-fine.
    pub fn may_restart(&self, host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase();
        !host.is_empty()
            && !self
                .restart_blocked
                .iter()
                .any(|blocked| blocked.eq_ignore_ascii_case(&host))
            && self
                .restart_allowed
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    }
}

/// What the model proposed, as recorded text and a number. Never an instruction
/// the executor follows directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmSuggestion {
    /// The action name, in the closed set.
    pub action: String,
    /// The model's own confidence, 0.0..=1.0.
    pub confidence: f64,
    /// The diagnosis text. Recorded in every outcome, including every escalation:
    /// it is the part a human actually wants.
    #[serde(default)]
    pub diagnosis: String,
}

/// The recorded facts the decision reads. Every field is something the doctor
/// already measured; this function adds none of its own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriageFacts {
    /// The kind prefix the failed cluster shares.
    #[serde(default)]
    pub base_kind: String,
    #[serde(default)]
    pub signature: FailureSignature,
    /// Failed jobs of this base kind in the scan window.
    #[serde(default)]
    pub cluster_count: u32,
    /// Times the doctor has been handed this job id inside the loop window.
    #[serde(default)]
    pub loop_count: u32,
    /// The loop window the count was measured over, recorded so the escalation
    /// text names it.
    #[serde(default)]
    pub loop_window_secs: f64,
    #[serde(default)]
    pub retry_budget: RetryBudget,
    #[serde(default)]
    pub lane: Lane,
    #[serde(default)]
    pub hosts: HostHealth,
    #[serde(default)]
    pub job_id: String,
    /// What the model proposed, if it was asked at all.
    #[serde(default)]
    pub llm: Option<LlmSuggestion>,
    /// Who the executor job is submitted as. `hive.job_create` refuses to submit
    /// a job with no `submitter_urn`, and a step cannot interpolate a prior step
    /// into its authored plane, so the only way the SOP's dispatch step can work
    /// is for the decision to carry it.
    #[serde(default)]
    pub submitter_urn: String,
    /// The branch the executor job works on. Also required by `hive.job_create`
    /// and also only available from the piped payload, for the same reason.
    #[serde(default)]
    pub head_branch: String,
    /// Historical input only; never substitutes for broker/executor approval.
    #[serde(default)]
    pub approved: bool,
    /// Historical input only; blanket grants no longer authorize destructive work.
    #[serde(default)]
    pub standing_auto_approve: bool,
}

/// The three shapes the SOP routes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageOutcome {
    /// Carry out [`TriageDecision::action`] through the executor.
    Act,
    /// Nothing happened, deliberately.
    NoAction,
    /// A human looks at this one.
    Escalate,
}

impl TriageOutcome {
    pub fn label(self) -> &'static str {
        match self {
            TriageOutcome::Act => "act",
            TriageOutcome::NoAction => "no_action",
            TriageOutcome::Escalate => "escalate",
        }
    }
}

impl std::fmt::Display for TriageOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Which rule decided. Carried in the output so the MNEMOS record says *why*,
/// and so a test can assert the precedence rather than only the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageRule {
    /// Rule 1: a protected lane is never touched.
    ProtectedLane,
    /// Rule 2: the loop threshold.
    LoopDetected,
    /// Rule 3: a known signature's fixed action.
    KnownSignature,
    /// Rule 4: a permanently unschedulable job.
    Unschedulable,
    /// Rule 5: a transient failure with budget left.
    TransientInBudget,
    /// The model proposed an action the class allows, at or above the floor.
    LlmSuggestionAccepted,
    /// The model proposed nothing.
    LlmSuggestionAbsent,
    /// The model proposed a name outside the closed set.
    LlmActionUnknown,
    /// The model proposed an action this class does not allow.
    LlmActionNotAllowed,
    /// The model proposed below the confidence floor.
    LlmConfidenceTooLow,
    /// The model's confidence is not a number on the scale at all: NaN, or outside
    /// 0.0..=1.0. Kept apart from [`TriageRule::LlmConfidenceTooLow`] because a
    /// proposal nobody can place and a proposal that was merely unsure are different
    /// facts, and the record is what an operator reads to tell a broken model from
    /// a cautious one.
    LlmConfidenceInvalid,
    /// The action names a host the fleet record does not permit restarting.
    HostNotAllowed,
    /// Nothing to do.
    NoActionNeeded,
}

impl TriageRule {
    pub fn label(self) -> &'static str {
        match self {
            TriageRule::ProtectedLane => "protected_lane",
            TriageRule::LoopDetected => "loop_detected",
            TriageRule::KnownSignature => "known_signature",
            TriageRule::Unschedulable => "unschedulable",
            TriageRule::TransientInBudget => "transient_in_budget",
            TriageRule::LlmSuggestionAccepted => "llm_suggestion_accepted",
            TriageRule::LlmSuggestionAbsent => "llm_suggestion_absent",
            TriageRule::LlmActionUnknown => "llm_action_unknown",
            TriageRule::LlmActionNotAllowed => "llm_action_not_allowed",
            TriageRule::LlmConfidenceTooLow => "llm_confidence_too_low",
            TriageRule::LlmConfidenceInvalid => "llm_confidence_invalid",
            TriageRule::HostNotAllowed => "host_not_allowed",
            TriageRule::NoActionNeeded => "no_action_needed",
        }
    }
}

impl std::fmt::Display for TriageRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// The whole decision: the outcome, the rule that produced it, the action the
/// executor would carry out, and the three scalars the SOP's routing reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriageDecision {
    /// The three-way outcome the SOP routes on.
    pub decision: TriageOutcome,
    /// The rule that decided it.
    pub rule: TriageRule,
    /// The action, present exactly when the outcome is `act` or `no_action`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<TriageAction>,
    /// True for every privileged action. Only the broker can approve its checkpoint.
    pub requires_approval: bool,
    /// True when the action is destructive at all, approval or not. Separate from
    /// `requires_approval` so a test can assert that covering the wait did not
    /// quietly declassify the action.
    pub destructive: bool,
    /// True when the executor is invoked. The routing language compares scalars,
    /// so this cannot be left to be inferred from `action`.
    pub needs_dispatch: bool,
    /// The model's diagnosis text, whenever the model was asked at all. Carried
    /// through an escalation on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnosis: Option<String>,
    /// Whether the model named the action that was taken. False for every
    /// deterministic rule, so a reader can tell a fixed policy from a proposal
    /// without parsing the rule.
    pub llm_action_used: bool,
    /// The escalation text, whenever the decision is an escalation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A versioned JSON executor envelope, present exactly when there is an action. This is
    /// what `hive.job_create` puts in the executor job's `description`, so it is
    /// a field of the DECISION and not of the SOP step: the SOP cannot interpolate
    /// a prior step into an authored plane, and the piped payload is the only
    /// value a job carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Who the executor job is submitted as, and the branch it works on. Carried
    /// through the decision because `hive.job_create` requires both and reads them
    /// from the piped payload — see [`TriageFacts::submitter_urn`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_urn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_branch: Option<String>,
}

impl TriageDecision {
    fn act(rule: TriageRule, action: TriageAction, facts: &TriageFacts) -> Self {
        let action = action.railed();
        let destructive = action.is_destructive();
        TriageDecision {
            decision: if action.needs_executor() {
                TriageOutcome::Act
            } else {
                TriageOutcome::NoAction
            },
            rule,
            needs_dispatch: action.needs_executor(),
            requires_approval: destructive,
            destructive,
            action: Some(action.clone()),
            // Named by the constructor so the payload the executor reads and the
            // payload the record keeps cannot be different strings.
            description: Some(
                json!({
                    "version": 1,
                    "job_id": facts.job_id,
                    "action": action,
                })
                .to_string(),
            ),
            // `None` when the doctor recorded none, so a job that cannot be
            // attributed is refused by `hive.job_create` rather than submitted
            // under an invented identity.
            submitter_urn: (!facts.submitter_urn.is_empty()).then(|| facts.submitter_urn.clone()),
            head_branch: (!facts.head_branch.is_empty()).then(|| facts.head_branch.clone()),
            diagnosis: facts
                .llm
                .as_ref()
                .map(|suggestion| suggestion.diagnosis.clone()),
            llm_action_used: matches!(rule, TriageRule::LlmSuggestionAccepted),
            reason: None,
        }
    }

    fn escalate(rule: TriageRule, reason: String, facts: &TriageFacts) -> Self {
        TriageDecision {
            decision: TriageOutcome::Escalate,
            rule,
            // An escalation emits no action at all, so there is nothing for the
            // executor to run and nothing to approve. This is what "never touch"
            // means structurally: there is no action to widen.
            action: None,
            // And nothing for the executor job to be told, which is the point: a
            // `doctor:execute` job is only ever created for a decision that HAS an
            // action.
            description: None,
            submitter_urn: None,
            head_branch: None,
            requires_approval: false,
            destructive: false,
            needs_dispatch: false,
            diagnosis: facts
                .llm
                .as_ref()
                .map(|suggestion| suggestion.diagnosis.clone()),
            llm_action_used: false,
            reason: Some(reason),
        }
    }
}

/// The decision function. Pure: no clock, no I/O, no model.
pub fn decide(facts: &TriageFacts) -> TriageDecision {
    // Rule 1. A lane the operator reserved is not the doctor's to act in, whatever
    // the classifier matched.
    if facts.lane.protected {
        return TriageDecision::escalate(
            TriageRule::ProtectedLane,
            format!(
                "protected lane: owner={} project={} is reported, never remediated",
                if facts.lane.owner.is_empty() {
                    "(none)"
                } else {
                    &facts.lane.owner
                },
                if facts.lane.project.is_empty() {
                    "(none)"
                } else {
                    &facts.lane.project
                }
            ),
            facts,
        );
    }

    // Rule 2. A loop means a broken worker is reclaiming; every automatic action
    // available here feeds it.
    if facts.loop_count >= LOOP_ESCALATE_THRESHOLD {
        let window = if facts.loop_window_secs > 0.0 {
            format!("{:.0}s", facts.loop_window_secs)
        } else {
            "the loop window".to_string()
        };
        return TriageDecision::escalate(
            TriageRule::LoopDetected,
            format!(
                "loop: {} doctor cycles for this job inside {} (threshold {}); \
                 a broken worker is reclaiming it",
                facts.loop_count, window, LOOP_ESCALATE_THRESHOLD
            ),
            facts,
        );
    }

    match &facts.signature {
        // Rule 3. The signature's action, verbatim, once the rails are applied.
        FailureSignature::Known { name, action } => {
            // The RAILED action is what is checked and what is acted on. Checking
            // one value and acting on another is only harmless while `railed()` is
            // idempotent and never touches a host — so the checked value IS the
            // executed value, and a future rail that rewrites a host cannot pass the
            // check and then write somewhere else.
            let railed = action.railed();
            match railed.target_host() {
                Some(host) if !facts.hosts.may_restart(host) => TriageDecision::escalate(
                    TriageRule::HostNotAllowed,
                    format!(
                        "signature {name} would restart a service on {host}, which the fleet \
                         record does not permit"
                    ),
                    facts,
                ),
                _ => TriageDecision::act(TriageRule::KnownSignature, railed, facts),
            }
        }
        // Rule 4.
        FailureSignature::Unschedulable { decline_reason } => TriageDecision::escalate(
            TriageRule::Unschedulable,
            format!(
                "unschedulable: {decline_reason}; the submitter has to create the branch or map \
                 the repo, no retry and no purge fixes that"
            ),
            facts,
        ),
        // Rule 5, then the model branch when the budget is spent.
        FailureSignature::Transient => {
            if facts.retry_budget.exhausted() {
                model_branch(facts, FailureSignature::Transient)
            } else {
                TriageDecision::act(
                    TriageRule::TransientInBudget,
                    TriageAction::ResubmitJobs {
                        base_kind: facts.base_kind.clone(),
                        // The cluster is the measurement: `cluster_count` failed jobs
                        // of this base kind were found, so the decision is about that
                        // many jobs and not about every failed job the executor can
                        // find. `MAX_BULK_JOBS` stays as the absolute ceiling, and a
                        // recorded zero (which the doctor should never write) reads as
                        // ONE rather than as "resubmit nothing" — the narrowest
                        // reading of a decision that has already found at least this
                        // job.
                        max: facts.cluster_count.clamp(1, MAX_BULK_JOBS),
                    },
                    facts,
                )
            }
        }
        FailureSignature::Unknown => model_branch(facts, FailureSignature::Unknown),
    }
}

/// The model branch: rule 6. The model proposes; this function decides whether
/// the proposal is admissible.
fn model_branch(facts: &TriageFacts, class: FailureSignature) -> TriageDecision {
    let Some(suggestion) = facts.llm.as_ref() else {
        return TriageDecision::escalate(
            TriageRule::LlmSuggestionAbsent,
            format!(
                "{} failure with no diagnosis: nothing the classifier matched and nothing the \
                 model proposed",
                class.allowlist_key()
            ),
            facts,
        );
    };

    let Some(label) = TriageAction::parse(&suggestion.action) else {
        return TriageDecision::escalate(
            TriageRule::LlmActionUnknown,
            format!(
                "the model proposed {:?}, which is not one of the actions this doctor may take",
                suggestion.action
            ),
            facts,
        );
    };

    let allowed = LLM_ACTION_ALLOWLIST
        .iter()
        .find(|(key, _)| *key == class.allowlist_key())
        .map(|(_, actions)| *actions)
        .unwrap_or(&[]);
    if !allowed.contains(&label) {
        return TriageDecision::escalate(
            TriageRule::LlmActionNotAllowed,
            format!(
                "{label} is not allowed for a {} failure (allowed: {})",
                class.allowlist_key(),
                if allowed.is_empty() {
                    "none".to_string()
                } else {
                    allowed.join(", ")
                }
            ),
            facts,
        );
    }

    // A confidence outside 0.0..=1.0 is not a confidence, and NaN compares false
    // against every bound — so a plain `confidence < floor` test would admit both.
    // Reject anything that is not an ordered number in range: a proposal nobody can
    // place on the scale is not a confident one. That is a MALFORMED number rather
    // than a low one, so it is recorded under its own rule: the operator reading
    // `llm_confidence_too_low` would go looking for a model that was merely unsure.
    let confidence = suggestion.confidence;
    if !(0.0..=1.0).contains(&confidence) {
        return TriageDecision::escalate(
            TriageRule::LlmConfidenceInvalid,
            format!(
                "the model proposed {label} at confidence {confidence}, which is not a number on \
                 0.0..=1.0"
            ),
            facts,
        );
    }
    if confidence < LLM_ACTION_MIN_CONFIDENCE {
        return TriageDecision::escalate(
            TriageRule::LlmConfidenceTooLow,
            format!(
                "the model proposed {label} at confidence {confidence}, below the \
                 {LLM_ACTION_MIN_CONFIDENCE:.1} floor"
            ),
            facts,
        );
    }

    // The only allowed action here is `release_to_queue`, which names no host —
    // but the check is written where every admissible action passes through it,
    // so widening an allowlist cannot quietly widen the blast radius.
    let action = match label {
        // The eligible kinds are the POLICY's list, never the model's: `LlmSuggestion`
        // has no field for kinds, so a proposal cannot narrow or widen what a
        // release touches. Accepting the action means accepting it for exactly
        // [`RELEASABLE_KINDS`].
        "release_to_queue" => TriageAction::ReleaseToQueue {
            release_eligible_kinds: RELEASABLE_KINDS
                .iter()
                .map(|kind| (*kind).to_string())
                .collect(),
        },
        other => {
            return TriageDecision::escalate(
                TriageRule::LlmActionNotAllowed,
                format!(
                    "{other} is listed for a {} failure but this decision has no branch that \
                     builds it; it is treated as not allowed rather than guessed at",
                    class.allowlist_key()
                ),
                facts,
            );
        }
    };
    TriageDecision::act(TriageRule::LlmSuggestionAccepted, action, facts)
}

/// `hive_doctor_triage.decide` capability. A pure function exposed as a step,
/// with the same shape as `fleet_hygiene.decide`.
pub struct HiveDoctorTriageDecideCapability;

impl HiveDoctorTriageDecideCapability {
    pub const ID: &'static str = "hive_doctor_triage.decide";
}

impl SopCapability for HiveDoctorTriageDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic doctor triage decision over the recorded failure facts",
            deterministic: true,
            idempotent: true,
            reversible: true,
            supports_retry: true,
            required_permissions: Vec::new(),
            // The schema describes what `execute_step` actually hands the
            // capability: the authored `with` plane plus the `input` frame the
            // engine wraps the piped payload in. So the record is declared under
            // `input`, for the reason named in `capability/mod.rs`.
            input_schema: Some(json!({
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": {
                        "type": "object",
                        "required": ["facts"],
                        "description": "the doctor's recorded facts ARE the run payload at step 1",
                        "properties": {
                            "facts": {
                                "type": "object",
                                // The keys `resolve_facts` refuses to decide without:
                                // every other field defaults, and the default is the
                                // permissive one, so a payload that omitted one would
                                // be a measurement nobody took read as a measurement
                                // that came back clean.
                                "required": [
                                    "base_kind",
                                    "signature",
                                    "cluster_count",
                                    "loop_count",
                                    "loop_window_secs",
                                    "retry_budget",
                                    "lane",
                                    "hosts",
                                    "submitter_urn",
                                    "head_branch"
                                ],
                                "properties": {
                                    "base_kind": { "type": "string" },
                                    "cluster_count": { "type": "integer", "minimum": 0 },
                                    "signature": { "type": "object" },
                                    "loop_count": { "type": "integer" },
                                    "loop_window_secs": { "type": "number" },
                                    "retry_budget": { "type": "object" },
                                    "lane": { "type": "object" },
                                    "hosts": { "type": "object" },
                                    "job_id": { "type": "string" },
                                    "submitter_urn": { "type": "string" },
                                    "head_branch": { "type": "string" },
                                    "llm": { "type": "object" },
                                    "approved": { "type": "boolean" },
                                    "standing_auto_approve": { "type": "boolean" }
                                }
                            }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision", "rule", "requires_approval", "destructive", "needs_dispatch", "llm_action_used"],
                "properties": {
                    "decision": { "type": "string", "enum": ["act", "no_action", "escalate"] },
                    "rule": { "type": "string" },
                    "action": { "type": "object" },
                    "description": { "type": "string" },
                    "submitter_urn": { "type": "string" },
                    "head_branch": { "type": "string" },
                    "requires_approval": { "type": "boolean" },
                    "destructive": { "type": "boolean" },
                    "needs_dispatch": { "type": "boolean" },
                    "diagnosis": { "type": "string" },
                    "llm_action_used": { "type": "boolean" },
                    "reason": { "type": "string" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let facts = match resolve_facts(&input) {
            Ok(facts) => facts,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        let mut output = serde_json::to_value(decide(&facts))?;
        output["content"] = Value::String(
            json!({"facts": input.get("input").unwrap_or(&input).get("facts"), "decision": output})
                .to_string(),
        );
        Ok(CapabilityResult::success(output))
    }
}

/// Read the facts from the step input: the piped run payload, or the authored
/// plane when there is no payload. **The measurement sits under `facts`** — the
/// doctor's event carries an envelope (`facts`, plus the envelope keys the
/// scanner adds) around it, exactly as `hive_intake` wraps its request in `job`
/// and `riskyeats_editorial` wraps its item in `item`. One shape, declared in the
/// SOP's `input:` and in `describe().input_schema`, so the two cannot disagree.
///
/// Exactly one source, or the step fails rather than deciding over a merge nobody
/// authored. An authored plane is any key OTHER than the `input` frame the
/// engine adds, so a `with: {}` step is payload-only.
/// The keys a `facts` object must carry.
///
/// `TriageFacts` defaults every field so a test can build one, but a payload that
/// OMITS one of these is not a measurement with a default — it is a measurement
/// that was never taken, and for most of them the default is the permissive one:
/// an unknown signature, an unprotected lane, a job nobody has looped, a retry
/// budget that reads as spent. `#[serde(default)]` therefore cannot be the fail-
/// closed behaviour this module promises, so the keys are required by name here.
///
/// The three that are NOT required are the ones whose absence is already the safe
/// answer: `llm` (absent means the model proposed nothing, which escalates),
/// `approved` and `standing_auto_approve` (absent means no approval, so a
/// destructive action waits for a human).
const REQUIRED_FACT_KEYS: &[&str] = &[
    "base_kind",
    "signature",
    "cluster_count",
    "loop_count",
    "loop_window_secs",
    "retry_budget",
    "lane",
    "hosts",
    "submitter_urn",
    "head_branch",
];

/// The JSON shape each required key must have, so a wrong-typed key is refused by
/// name instead of surfacing as a serde message about a struct field.
const REQUIRED_FACT_KEY_SHAPES: &[(&str, &str)] = &[
    ("base_kind", "string"),
    ("signature", "object"),
    ("cluster_count", "integer"),
    ("loop_count", "integer"),
    ("loop_window_secs", "number"),
    ("retry_budget", "object"),
    ("lane", "object"),
    ("hosts", "object"),
    ("submitter_urn", "string"),
    ("head_branch", "string"),
];

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn resolve_facts(input: &Value) -> std::result::Result<TriageFacts, String> {
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "hive_doctor_triage.decide",
            "facts",
            "the doctor's recorded facts are the run payload under `facts`; pipe them or set them \
             in the step's `with`",
        )
    })?;
    let record = source
        .get("facts")
        .filter(|facts| facts.is_object())
        .ok_or_else(|| {
            "hive_doctor_triage.decide: the payload has no `facts` object — the doctor's recorded \
         measurement is what this decision reads, and it does not infer one"
                .to_string()
        })?;
    // A key that is present but the WRONG SHAPE — or present and EMPTY, which is
    // the same defect wearing a string: an empty `submitter_urn` produces a decision
    // that claims to dispatch and then cannot name anybody. Both are named here,
    // because "facts are malformed" without a key sends an operator to the whole
    // payload.
    for (key, expected) in REQUIRED_FACT_KEY_SHAPES {
        let Some(value) = record.get(*key) else {
            continue;
        };
        let ok = match *expected {
            "object" => value.is_object(),
            "string" => value.as_str().is_some_and(|text| !text.trim().is_empty()),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            _ => true,
        };
        if !ok {
            return Err(format!(
                "hive_doctor_triage.decide: the recorded fact `{key}` is {} — the decision fails \
                 closed rather than deciding over a measurement nobody took",
                if value.as_str().is_some_and(|text| text.trim().is_empty()) {
                    "empty".to_string()
                } else {
                    format!("a {}, not a {expected}", type_name(value))
                }
            ));
        }
    }
    let missing: Vec<&str> = REQUIRED_FACT_KEYS
        .iter()
        .copied()
        .filter(|key| record.get(*key).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "hive_doctor_triage.decide: the recorded facts are missing {} — the decision fails \
             closed rather than deciding over a measurement nobody took",
            missing.join(", ")
        ));
    }
    serde_json::from_value(record.clone())
        .map_err(|error| format!("hive_doctor_triage.decide: facts are malformed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> TriageFacts {
        TriageFacts {
            base_kind: "zeroclaw".to_string(),
            cluster_count: 3,
            loop_count: 0,
            loop_window_secs: 1800.0,
            job_id: "job-1".to_string(),
            submitter_urn: "urn:agent:hive".to_string(),
            head_branch: "hive/doctor-job-1".to_string(),
            ..TriageFacts::default()
        }
    }

    fn hosts() -> HostHealth {
        HostHealth {
            restart_allowed: vec!["host_a".to_string(), "host_b".to_string()],
            restart_blocked: vec!["host_c".to_string(), "host_d".to_string()],
        }
    }

    fn known(action: TriageAction) -> FailureSignature {
        FailureSignature::Known {
            name: "token_mismatch".to_string(),
            action,
        }
    }

    /// Rule 1, both directions: a protected lane never acts, whatever the failure.
    #[test]
    fn a_protected_lane_is_never_touched() {
        for signature in [
            FailureSignature::Transient,
            FailureSignature::Unschedulable {
                decline_reason: "no_repo_mapping".to_string(),
            },
            FailureSignature::Unknown,
            known(TriageAction::CancelJobs {
                base_kind: "zeroclaw".to_string(),
                max: 20,
            }),
            known(TriageAction::RestartService {
                host: "host_a".to_string(),
                service: "zeroclaw-worker@1.service".to_string(),
            }),
        ] {
            let mut record = facts();
            record.signature = signature.clone();
            record.lane = Lane {
                owner: "riskyeats".to_string(),
                project: "riskyeats".to_string(),
                protected: true,
            };
            // Even a model that is certain, and an approval someone pre-recorded.
            record.llm = Some(LlmSuggestion {
                action: "release_to_queue".to_string(),
                confidence: 1.0,
                diagnosis: "looks transient".to_string(),
            });
            record.approved = true;

            let decision = decide(&record);
            assert_eq!(
                decision.decision,
                TriageOutcome::Escalate,
                "signature {signature:?} must not act on a protected lane"
            );
            assert_eq!(decision.rule, TriageRule::ProtectedLane);
            assert_eq!(
                decision.action, None,
                "no action at all: there is nothing to widen"
            );
            assert!(!decision.needs_dispatch, "nothing to dispatch");
            assert!(
                !decision.requires_approval,
                "nothing destructive to approve"
            );
            assert!(
                !decision.destructive,
                "an escalation is not a destructive action waiting on a gate"
            );
        }
    }

    /// The same records with the lane unprotected do act, so the test above is
    /// about the lane and not about the rest of the policy refusing everything.
    #[test]
    fn an_unprotected_lane_is_not_the_same_rule() {
        let mut record = facts();
        record.signature = FailureSignature::Transient;
        record.retry_budget = RetryBudget { limit: 3, used: 1 };
        let decision = decide(&record);
        assert_eq!(decision.decision, TriageOutcome::Act);
        assert_eq!(decision.rule, TriageRule::TransientInBudget);
        assert_ne!(decision.rule, TriageRule::ProtectedLane);
    }

    /// Rule 2, the threshold in both directions, and its precedence over the
    /// known-signature rule.
    #[test]
    fn a_loop_escalates_at_the_threshold() {
        let mut record = facts();
        record.signature = known(TriageAction::DispatchCodexFix {
            task: "re-pair the gateway".to_string(),
        });

        record.loop_count = LOOP_ESCALATE_THRESHOLD - 1;
        let below = decide(&record);
        assert_eq!(
            below.rule,
            TriageRule::KnownSignature,
            "two cycles is below the threshold"
        );

        record.loop_count = LOOP_ESCALATE_THRESHOLD;
        let at = decide(&record);
        assert_eq!(at.decision, TriageOutcome::Escalate);
        assert_eq!(at.rule, TriageRule::LoopDetected);
        assert_eq!(at.action, None);
        let reason = at.reason.expect("an escalation names why");
        assert!(
            reason.contains("3 doctor cycles"),
            "the escalation names the count: {reason}"
        );

        record.loop_count = LOOP_ESCALATE_THRESHOLD + 5;
        assert_eq!(decide(&record).rule, TriageRule::LoopDetected);
    }

    /// Rule 3: the signature's action is taken verbatim, with no model consulted.
    #[test]
    fn a_known_signature_takes_its_fixed_action() {
        let mut record = facts();
        record.signature = known(TriageAction::DispatchCodexFix {
            task: "re-pair the gateway".to_string(),
        });
        // A model that disagrees must not change a fixed action.
        record.llm = Some(LlmSuggestion {
            action: "no_action".to_string(),
            confidence: 1.0,
            diagnosis: "I would not bother".to_string(),
        });
        let decision = decide(&record);
        assert_eq!(decision.decision, TriageOutcome::Act);
        assert_eq!(decision.rule, TriageRule::KnownSignature);
        assert!(!decision.llm_action_used, "the model did not decide this");
        assert_eq!(
            decision.action,
            Some(TriageAction::DispatchCodexFix {
                task: "re-pair the gateway".to_string()
            })
        );
        assert!(decision.needs_dispatch);
        assert!(decision.requires_approval);
        // The diagnosis is still recorded: it is the operator's, not the doctor's.
        assert_eq!(decision.diagnosis.as_deref(), Some("I would not bother"));
    }

    /// A known signature whose fixed action is destructive waits for a human, and
    /// the wait is what the SOP routes on.
    #[test]
    fn a_destructive_fixed_action_requires_approval() {
        for action in [
            TriageAction::CancelJobs {
                base_kind: "zeroclaw".to_string(),
                max: 20,
            },
            TriageAction::DlqRemove {
                job_id: "dead-1".to_string(),
            },
            TriageAction::RestartService {
                host: "host_a".to_string(),
                service: "zeroclaw-doctor.service".to_string(),
            },
        ] {
            let mut record = facts();
            record.signature = known(action.clone());
            record.hosts = hosts();

            let gated = decide(&record);
            assert_eq!(gated.decision, TriageOutcome::Act, "{action:?}");
            assert!(gated.destructive, "{action:?} is destructive");
            assert!(gated.requires_approval, "{action:?} waits for a human");
            assert!(gated.needs_dispatch, "covering the wait removes the wait");

            // Payload flags are not authenticated approval evidence.
            record.approved = true;
            let approved = decide(&record);
            assert!(approved.requires_approval);
            assert!(approved.destructive);
            assert!(approved.needs_dispatch);

            record.approved = false;
            record.standing_auto_approve = true;
            let standing = decide(&record);
            assert!(standing.requires_approval);
            assert!(standing.destructive);
            assert_eq!(standing.action, Some(action.railed()));
        }
    }

    /// The rails apply to a configured signature too, not only to a model's
    /// proposal: the bulk cap and the releasable-kind list are the doctor's, and
    /// operator configuration does not raise them.
    #[test]
    fn the_rails_apply_to_a_known_signature() {
        let mut record = facts();
        record.signature = known(TriageAction::CancelJobs {
            base_kind: "zeroclaw".to_string(),
            max: 5_000,
        });
        assert_eq!(
            decide(&record).action,
            Some(TriageAction::CancelJobs {
                base_kind: "zeroclaw".to_string(),
                max: MAX_BULK_JOBS,
            }),
            "a signature cannot raise the bulk cap"
        );

        record.signature = known(TriageAction::ReleaseToQueue {
            release_eligible_kinds: vec![
                "zeroclaw".to_string(),
                "doctor".to_string(),
                "rm -rf".to_string(),
            ],
        });
        let released = decide(&record);
        let TriageAction::ReleaseToQueue {
            release_eligible_kinds,
        } = released.action.unwrap()
        else {
            panic!("expected a release");
        };
        assert_eq!(
            release_eligible_kinds,
            vec!["zeroclaw".to_string()],
            "only allowlisted worker kinds survive, and doctor is not one of them"
        );
    }

    /// A restart whose host is not in the recorded allowlist is refused — the
    /// `host_e` shape, where the prompt offered a host the fleet table did not
    /// have. An absent allowlist means no host at all.
    #[test]
    fn a_restart_outside_the_recorded_allowlist_escalates() {
        let mut record = facts();
        record.signature = known(TriageAction::RestartService {
            host: "host_e".to_string(),
            service: "zeroclaw-worker@1.service".to_string(),
        });
        record.hosts = hosts();
        let refused = decide(&record);
        assert_eq!(refused.decision, TriageOutcome::Escalate);
        assert_eq!(refused.rule, TriageRule::HostNotAllowed);
        assert!(
            refused.reason.unwrap().contains("host_e"),
            "the escalation names the host"
        );

        // Blocked wins over allowed, so a stale allowlist cannot re-open HOST_C.
        record.signature = known(TriageAction::RestartService {
            host: "host_c".to_string(),
            service: "zeroclaw-worker@1.service".to_string(),
        });
        record.hosts = HostHealth {
            restart_allowed: vec!["host_c".to_string(), "host_e".to_string()],
            restart_blocked: vec!["host_c".to_string()],
        };
        assert_eq!(decide(&record).rule, TriageRule::HostNotAllowed);

        // A host that IS allowed restarts.
        record.hosts = hosts();
        record.signature = known(TriageAction::RestartService {
            host: "HOST_A".to_string(),
            service: "zeroclaw-doctor.service".to_string(),
        });
        let allowed = decide(&record);
        assert_eq!(allowed.rule, TriageRule::KnownSignature);
        assert!(allowed.requires_approval, "and still waits for a human");

        // An empty allowlist is an empty blast radius.
        record.hosts = HostHealth::default();
        assert_eq!(decide(&record).rule, TriageRule::HostNotAllowed);
    }

    /// Rule 4, both directions.
    #[test]
    fn an_unschedulable_job_escalates() {
        let mut record = facts();
        record.signature = FailureSignature::Unschedulable {
            decline_reason: "no_repo_mapping".to_string(),
        };
        let decision = decide(&record);
        assert_eq!(decision.decision, TriageOutcome::Escalate);
        assert_eq!(decision.rule, TriageRule::Unschedulable);
        assert_eq!(decision.action, None);
        assert!(decision.reason.unwrap().contains("no_repo_mapping"));

        // Not unschedulable: the same record is a resubmit.
        record.signature = FailureSignature::Transient;
        record.retry_budget = RetryBudget { limit: 3, used: 0 };
        assert_eq!(decide(&record).rule, TriageRule::TransientInBudget);
    }

    /// Rule 5, the budget boundary in both directions, and the zero-limit
    /// reading.
    #[test]
    fn a_transient_failure_resubmits_only_within_budget() {
        let mut record = facts();
        record.signature = FailureSignature::Transient;

        record.retry_budget = RetryBudget { limit: 3, used: 2 };
        record.cluster_count = MAX_BULK_JOBS;
        let within = decide(&record);
        assert_eq!(within.decision, TriageOutcome::Act);
        assert_eq!(within.rule, TriageRule::TransientInBudget);
        assert_eq!(
            within.action,
            Some(TriageAction::ResubmitJobs {
                base_kind: "zeroclaw".to_string(),
                max: MAX_BULK_JOBS,
            }),
            "a cluster at the ceiling still resubmits at the ceiling"
        );
        assert!(!within.requires_approval, "a requeue destroys nothing");

        // The bulk cap is a CEILING, not the number: a decision about a cluster of
        // two is a decision about two jobs, and the executor must not go looking
        // for twenty more of the same base kind.
        record.cluster_count = 2;
        assert_eq!(
            decide(&record).action,
            Some(TriageAction::ResubmitJobs {
                base_kind: "zeroclaw".to_string(),
                max: 2,
            })
        );
        record.cluster_count = 999;
        assert!(matches!(
            decide(&record).action,
            Some(TriageAction::ResubmitJobs { max, .. }) if max == MAX_BULK_JOBS
        ));
        // And a recorded zero reads as one job, not as "resubmit nothing": the
        // narrowest reading of a decision about at least this job.
        record.cluster_count = 0;
        assert!(matches!(
            decide(&record).action,
            Some(TriageAction::ResubmitJobs { max: 1, .. })
        ));
        record.cluster_count = MAX_BULK_JOBS;

        record.retry_budget = RetryBudget { limit: 3, used: 3 };
        let spent = decide(&record);
        assert_eq!(spent.decision, TriageOutcome::Escalate);
        assert!(
            !matches!(
                spent.rule,
                TriageRule::LlmSuggestionAccepted | TriageRule::TransientInBudget
            ),
            "a spent budget is not a licence to resubmit again: {:?}",
            spent.rule
        );

        // A budget of zero allows no retries, so it is spent.
        record.retry_budget = RetryBudget::default();
        assert!(record.retry_budget.exhausted());
        assert_eq!(decide(&record).decision, TriageOutcome::Escalate);

        // More uses than the limit saturates to spent rather than wrapping.
        record.retry_budget = RetryBudget { limit: 3, used: 99 };
        assert!(record.retry_budget.exhausted());
    }

    /// Rule 6, the happy path: an allowed action at or above the floor is taken.
    #[test]
    fn an_allowed_suggestion_at_the_floor_is_taken() {
        let mut record = facts();
        record.signature = FailureSignature::Unknown;
        record.llm = Some(LlmSuggestion {
            action: "release_to_queue".to_string(),
            confidence: LLM_ACTION_MIN_CONFIDENCE,
            diagnosis: "the worker was evicted mid-run".to_string(),
        });
        let decision = decide(&record);
        assert_eq!(decision.decision, TriageOutcome::Act);
        assert_eq!(decision.rule, TriageRule::LlmSuggestionAccepted);
        assert!(decision.llm_action_used);
        assert!(decision.needs_dispatch);
        assert!(!decision.destructive, "a release is not destructive");
        assert!(!decision.requires_approval);
        assert_eq!(
            decision.diagnosis.as_deref(),
            Some("the worker was evicted mid-run")
        );
        let TriageAction::ReleaseToQueue {
            release_eligible_kinds,
        } = decision.action.unwrap()
        else {
            panic!("expected a release");
        };
        assert_eq!(
            release_eligible_kinds,
            RELEASABLE_KINDS
                .iter()
                .map(|k| k.to_string())
                .collect::<Vec<_>>(),
            "the decision names the kinds itself; the model does not choose them"
        );
    }

    /// Rule 6, the rejections, each with the diagnosis kept.
    #[test]
    fn a_suggestion_outside_the_policy_escalates_with_its_diagnosis() {
        let cases: Vec<(LlmSuggestion, TriageRule)> = vec![
            (
                LlmSuggestion {
                    action: "rm_slash_rf".to_string(),
                    confidence: 1.0,
                    diagnosis: "clean it up".to_string(),
                },
                TriageRule::LlmActionUnknown,
            ),
            (
                LlmSuggestion {
                    action: "no_action".to_string(),
                    confidence: 1.0,
                    diagnosis: "nothing to do".to_string(),
                },
                TriageRule::LlmActionNotAllowed,
            ),
            (
                LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: 0.69,
                    diagnosis: "probably fine".to_string(),
                },
                TriageRule::LlmConfidenceTooLow,
            ),
            // A confidence nobody can order is not a confident proposal. NaN
            // compares false against every bound, so a plain `< floor` test would
            // let it through; this cell is what keeps the NaN guard honest. It is
            // recorded as MALFORMED rather than as low: an operator reading
            // `llm_confidence_too_low` would go looking for a model that was merely
            // unsure, and this is a model that returned something that is not a
            // number on the scale.
            (
                LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: f64::NAN,
                    diagnosis: "no idea".to_string(),
                },
                TriageRule::LlmConfidenceInvalid,
            ),
            // Above the range. A confidence of 1.5 is not a confident proposal, it
            // is a malformed field, and accepting it would let a model assert
            // certainty by writing a number outside the scale.
            (
                LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: 1.5,
                    diagnosis: "certain, somehow".to_string(),
                },
                TriageRule::LlmConfidenceInvalid,
            ),
            (
                LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: -0.2,
                    diagnosis: "very unsure, very confident".to_string(),
                },
                TriageRule::LlmConfidenceInvalid,
            ),
        ];
        for (suggestion, rule) in cases {
            let mut record = facts();
            record.signature = FailureSignature::Unknown;
            record.llm = Some(suggestion.clone());
            let decision = decide(&record);
            assert_eq!(decision.decision, TriageOutcome::Escalate, "{suggestion:?}");
            assert_eq!(decision.rule, rule, "{suggestion:?}");
            assert_eq!(decision.action, None, "{suggestion:?}");
            assert_eq!(
                decision.diagnosis.as_deref(),
                Some(suggestion.diagnosis.as_str()),
                "the diagnosis survives the rejection: {suggestion:?}"
            );
            assert!(!decision.needs_dispatch);
        }

        // And no suggestion at all.
        let mut record = facts();
        record.signature = FailureSignature::Unknown;
        let absent = decide(&record);
        assert_eq!(absent.rule, TriageRule::LlmSuggestionAbsent);
        assert_eq!(absent.decision, TriageOutcome::Escalate);
        assert_eq!(absent.diagnosis, None);
    }

    /// The task IS the model's diagnosis, so a diagnosis of nothing is a task of
    /// nothing. `dispatch_codex_fix` at full confidence used to produce
    /// `DispatchCodexFix { task: "" }` with `needs_dispatch: true`: the executor
    /// would be invoked with an empty job.
    #[test]
    fn an_empty_diagnosis_escalates_rather_than_dispatching_an_empty_task() {
        for diagnosis in ["", "   ", "\n\t "] {
            let mut record = facts();
            record.signature = FailureSignature::Transient;
            record.retry_budget = RetryBudget { limit: 3, used: 3 };
            record.llm = Some(LlmSuggestion {
                action: "dispatch_codex_fix".to_string(),
                confidence: 1.0,
                diagnosis: diagnosis.to_string(),
            });
            let decision = decide(&record);
            assert_eq!(
                decision.rule,
                TriageRule::LlmActionNotAllowed,
                "{diagnosis:?} must not become a task"
            );
            assert_eq!(decision.decision, TriageOutcome::Escalate);
            assert_eq!(decision.action, None, "{diagnosis:?}");
            assert!(!decision.needs_dispatch);
        }

        // Non-empty model prose is also untrusted executable work.
        let mut record = facts();
        record.signature = FailureSignature::Transient;
        record.llm = Some(LlmSuggestion {
            action: "dispatch_codex_fix".into(),
            confidence: 1.0,
            diagnosis: "restart the host".into(),
        });
        assert_eq!(decide(&record).rule, TriageRule::LlmActionNotAllowed);
    }

    /// **The named case.** `cancel_jobs` at confidence 0.3 escalates and purges
    /// nothing — and so does every other confidence, because no class's allowlist
    /// contains a destructive action. Enumerated rather than asserted once, so
    /// the invariant is the test.
    #[test]
    fn cancel_at_any_confidence_escalates_and_never_purges() {
        for signature in [FailureSignature::Unknown, FailureSignature::Transient] {
            for confidence in [0.0, 0.3, 0.69, 0.7, 0.9, 0.99, 1.0] {
                let mut record = facts();
                record.signature = signature.clone();
                record.retry_budget = RetryBudget { limit: 0, used: 0 };
                record.llm = Some(LlmSuggestion {
                    action: "cancel_jobs".to_string(),
                    confidence,
                    diagnosis: "the payload looks malformed".to_string(),
                });
                let decision = decide(&record);
                assert_eq!(
                    decision.decision,
                    TriageOutcome::Escalate,
                    "{signature:?} at confidence {confidence} must escalate"
                );
                assert_eq!(decision.action, None);
                assert!(!decision.needs_dispatch);
                assert_eq!(
                    decision.diagnosis.as_deref(),
                    Some("the payload looks malformed")
                );
            }
        }
    }

    /// The same invariant for every other destructive action.
    #[test]
    fn no_destructive_action_is_reachable_from_a_model_suggestion() {
        for (class, allowed) in LLM_ACTION_ALLOWLIST {
            for label in *allowed {
                // `ALL` is a const array, so the lookup borrows a temporary; bind
                // the boolean rather than the reference so the assert cannot
                // outlive it.
                let destructive = TriageAction::ALL
                    .iter()
                    .find(|candidate| candidate.label() == *label)
                    .unwrap_or_else(|| panic!("{label} is not a real action"))
                    .is_destructive();
                assert!(
                    !destructive,
                    "the {class} allowlist contains the destructive action {label}"
                );
            }
        }
        // And the property the table cannot state by inspection: every destructive
        // action is refused as a suggestion at full confidence, for every class
        // that consults the model.
        for class in [FailureSignature::Unknown, FailureSignature::Transient] {
            for action in TriageAction::ALL.iter().filter(|a| a.is_destructive()) {
                let mut record = facts();
                record.signature = class.clone();
                record.hosts = hosts();
                record.llm = Some(LlmSuggestion {
                    action: action.label().to_string(),
                    confidence: 1.0,
                    diagnosis: "certain".to_string(),
                });
                let decision = decide(&record);
                assert_eq!(
                    decision.rule,
                    TriageRule::LlmActionNotAllowed,
                    "{:?} accepted {:?} from a model",
                    class,
                    action.label()
                );
                assert_eq!(decision.action, None);
            }
        }
    }

    /// The two classes have genuinely different allowlists, so the table is
    /// load-bearing rather than one list written twice.
    #[test]
    fn the_allowlist_is_per_class() {
        let transient = LLM_ACTION_ALLOWLIST
            .iter()
            .find(|(key, _)| *key == "transient")
            .map(|(_, actions)| *actions)
            .unwrap();
        let unknown = LLM_ACTION_ALLOWLIST
            .iter()
            .find(|(key, _)| *key == "unknown")
            .map(|(_, actions)| *actions)
            .unwrap();
        assert_eq!(transient, unknown);
        assert!(!transient.contains(&"dispatch_codex_fix"));
        let mut record = facts();
        record.signature = FailureSignature::Transient;
        record.llm = Some(LlmSuggestion {
            action: "dispatch_codex_fix".into(),
            confidence: 0.8,
            diagnosis: "restart the host".into(),
        });
        assert_eq!(decide(&record).rule, TriageRule::LlmActionNotAllowed);

        // The same proposal on an unknown failure is refused.
        record.signature = FailureSignature::Unknown;
        assert_eq!(decide(&record).rule, TriageRule::LlmActionNotAllowed);
    }

    /// A model-proposed release names no host, but the host check is still on the
    /// path: an empty host is refused rather than treated as unrestricted.
    #[test]
    fn may_restart_admits_only_a_recorded_host_and_ignores_case_and_padding() {
        let health = hosts();
        assert!(!health.may_restart(""));
        assert!(!health.may_restart("   "));
        assert!(!health.may_restart("nowhere"));
        assert!(health.may_restart("host_a"));
        assert!(health.may_restart("  HOST_A  "));
        assert!(!HostHealth::default().may_restart("host_a"));
    }

    /// `no_action` is a real decision: it closes the triage and dispatches nobody.
    #[test]
    fn a_no_action_signature_acts_on_nobody() {
        let mut record = facts();
        record.signature = known(TriageAction::NoAction);
        let decision = decide(&record);
        assert_eq!(decision.decision, TriageOutcome::NoAction);
        assert_eq!(decision.rule, TriageRule::KnownSignature);
        assert!(!decision.needs_dispatch);
        assert!(!decision.destructive);
        assert!(!decision.requires_approval);
        assert_eq!(decision.action, Some(TriageAction::NoAction));
    }

    /// An absent record is an unclassified failure, not an invitation to guess.
    #[test]
    fn the_default_facts_escalate_rather_than_guess() {
        let decision = decide(&TriageFacts::default());
        assert_eq!(decision.decision, TriageOutcome::Escalate);
        assert_eq!(decision.rule, TriageRule::LlmSuggestionAbsent);
        assert_eq!(decision.action, None);
        assert_eq!(FailureSignature::default(), FailureSignature::Unknown);
    }

    /// The decision is a function: the same facts, the same bytes, every time.
    #[test]
    fn the_decision_is_deterministic() {
        let mut record = facts();
        record.signature = FailureSignature::Unknown;
        record.llm = Some(LlmSuggestion {
            action: "release_to_queue".to_string(),
            confidence: 0.91,
            diagnosis: "d".to_string(),
        });
        let first = decide(&record);
        assert_eq!(first, decide(&record));
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&decide(&record)).unwrap()
        );
    }

    #[test]
    fn the_policy_constants_are_the_policy() {
        assert_eq!(LOOP_ESCALATE_THRESHOLD, 3);
        assert_eq!(LLM_ACTION_MIN_CONFIDENCE, 0.7);
        assert_eq!(MAX_BULK_JOBS, 20);
        assert!(!RELEASABLE_KINDS.contains(&"doctor"));
        assert!(
            LLM_ACTION_ALLOWLIST
                .iter()
                .all(|(_, actions)| !actions.is_empty())
        );
        // The count is a TRIPWIRE, not a fact about the fleet: adding an action
        // without re-checking the allowlist tables and this number is the mistake it
        // exists to make loud.
        assert_eq!(TriageAction::ALL.len(), 7);
    }

    #[test]
    fn an_unknown_action_name_is_never_a_default() {
        for name in [
            "",
            "  ",
            "release",
            "RELEASE_TO_QUEUE",
            "rm -rf /",
            "doctor",
        ] {
            assert_eq!(
                TriageAction::parse(name),
                None,
                "{name:?} is not one of the seven actions"
            );
        }
        for action in TriageAction::ALL {
            assert_eq!(TriageAction::parse(action.label()), Some(action.label()));
        }
        // Names are compared trimmed and exactly: no prefix, no case folding.
        assert_eq!(
            TriageAction::parse(" release_to_queue "),
            Some("release_to_queue")
        );
    }

    // ── capability surface ────────────────────────────────────────

    fn ctx() -> CapabilityContext {
        CapabilityContext {
            run_id: "r1".into(),
            sop_name: "s".into(),
            step_number: 1,
            sop_location: None,
        }
    }

    /// The measurement sits under `facts`: the doctor's event carries an envelope
    /// around it. This is the shape the SOP's step-1 input contract declares, and
    /// it carries every key that contract requires.
    #[test]
    fn capability_decides_from_a_piped_facts_payload() {
        let input = json!({
            "input": {"facts": complete_facts(json!({
                "cluster_count": 7,
                "loop_count": 4,
                "loop_window_secs": 1800,
                "signature": {"class": "transient"},
                "retry_budget": {"limit": 3, "used": 0}
            }))}
        });
        let out = HiveDoctorTriageDecideCapability
            .execute(ctx(), input)
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.output["decision"], "escalate");
        assert_eq!(out.output["rule"], "loop_detected");
        assert_eq!(out.output["needs_dispatch"], false);

        // A transient failure with budget left resubmits.
        let wrapped = json!({
            "input": {"facts": complete_facts(json!({
                "signature": {"class": "transient"},
                "retry_budget": {"limit": 3, "used": 0}
            }))}
        });
        let out = HiveDoctorTriageDecideCapability
            .execute(ctx(), wrapped)
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.output["decision"], "act");
        assert_eq!(out.output["rule"], "transient_in_budget");
    }

    /// The wrapper is the declared contract, so a payload without it fails rather
    /// than being read as an all-default record — an absent measurement is not a
    /// measurement with every field empty.
    #[test]
    fn a_payload_without_the_facts_wrapper_fails_rather_than_defaulting() {
        let out = HiveDoctorTriageDecideCapability
            .execute(ctx(), json!({"input": {"base_kind": "zeroclaw"}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no `facts` object"));
    }

    /// A `facts` object carrying every key `REQUIRED_FACT_KEYS` names, with `over`
    /// laid on top — so a test payload can be one field wrong rather than nine
    /// fields wrong.
    fn complete_facts(over: Value) -> Value {
        let mut object = json!({
            "base_kind": "zeroclaw",
            "signature": {"class": "transient"},
            "cluster_count": 3,
            "loop_count": 0,
            "loop_window_secs": 1800,
            "retry_budget": {"limit": 3, "used": 0},
            "lane": {"owner": "zeroclaw", "project": "zeroclaw", "protected": false},
            "hosts": {"restart_allowed": ["host_a"], "restart_blocked": ["host_c"]},
            "submitter_urn": "urn:agent:hive",
            "head_branch": "hive/doctor-job-1"
        });
        for (key, value) in over.as_object().expect("an object") {
            object[key] = value.clone();
        }
        object
    }

    #[test]
    fn capability_fails_closed_on_malformed_facts() {
        let out = HiveDoctorTriageDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no facts"));

        // A wrong TYPE is refused by NAME rather than as an anonymous "malformed":
        // every required key is present and one of them is the wrong shape.
        for (key, wrong) in [
            ("base_kind", json!(3)),
            ("signature", json!("unknown")),
            ("lane", json!(null)),
            ("hosts", json!([])),
            ("loop_count", json!("four")),
            ("retry_budget", json!(7)),
        ] {
            let mut over = json!({});
            over[key] = wrong.clone();
            let out = HiveDoctorTriageDecideCapability
                .execute(ctx(), json!({"input": {"facts": complete_facts(over)}}))
                .unwrap();
            assert!(!out.success, "{key}: {wrong} must not decide");
            let error = out.error.unwrap();
            assert!(
                error.contains(key) && error.contains("fails closed"),
                "{key}: {error}"
            );
        }

        let out = HiveDoctorTriageDecideCapability
            .execute(
                ctx(),
                json!({"base_kind": "a", "input": {"facts": complete_facts(json!({"base_kind": "a"}))}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("exactly one"));
    }

    /// `#[serde(default)]` on every field made a `facts` object that recorded
    /// nothing look like a record in which everything came back clean: an unknown
    /// signature, an unprotected lane, a job nobody has looped. The keys the
    /// policy's rails depend on are therefore REQUIRED, and a payload missing one
    /// fails rather than deciding.
    #[test]
    fn a_facts_object_without_the_rails_fails_rather_than_defaulting() {
        for missing in REQUIRED_FACT_KEYS {
            let mut record = serde_json::to_value(facts()).unwrap();
            record.as_object_mut().unwrap().remove(*missing);
            let out = HiveDoctorTriageDecideCapability
                .execute(ctx(), json!({"input": {"facts": record}}))
                .unwrap();
            assert!(
                !out.success,
                "a facts object without {missing} must not decide"
            );
            let error = out.error.unwrap();
            assert!(
                error.contains(missing) && error.contains("fails closed"),
                "{missing}: {error}"
            );
        }

        // The whole object absent is the same refusal, named.
        let empty = HiveDoctorTriageDecideCapability
            .execute(ctx(), json!({"input": {"facts": {}}}))
            .unwrap();
        assert!(!empty.success);
        for missing in REQUIRED_FACT_KEYS {
            assert!(
                empty.error.clone().unwrap().contains(missing),
                "{missing} must be named"
            );
        }

        // The fields that are NOT required default to the safe answer, and the
        // decision still holds: no proposal, no approval, no standing approve, and
        // no job id to record. `cluster_count` IS required — it bounds the resubmit —
        // so it is not in this list.
        let mut record = serde_json::to_value(facts()).unwrap();
        let object = record.as_object_mut().unwrap();
        for optional in ["llm", "approved", "standing_auto_approve", "job_id"] {
            object.remove(optional);
        }
        let out = HiveDoctorTriageDecideCapability
            .execute(ctx(), json!({"input": {"facts": record}}))
            .unwrap();
        assert!(out.success, "{}", out.error.clone().unwrap_or_default());
        assert_eq!(
            out.output["decision"], "escalate",
            "an absent proposal escalates"
        );
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        let schema = HiveDoctorTriageDecideCapability
            .describe()
            .output_schema
            .unwrap();
        let outcomes: Vec<TriageFacts> = vec![
            TriageFacts {
                base_kind: "zeroclaw".to_string(),
                signature: FailureSignature::Transient,
                retry_budget: RetryBudget { limit: 3, used: 0 },
                ..facts()
            },
            facts(),
            TriageFacts {
                base_kind: "zeroclaw".to_string(),
                signature: known(TriageAction::NoAction),
                ..facts()
            },
            TriageFacts {
                base_kind: "zeroclaw".to_string(),
                lane: Lane {
                    owner: "riskyeats".to_string(),
                    project: "riskyeats".to_string(),
                    protected: true,
                },
                llm: Some(LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: 1.0,
                    diagnosis: "d".to_string(),
                }),
                ..facts()
            },
            TriageFacts {
                base_kind: "zeroclaw".to_string(),
                signature: FailureSignature::Unknown,
                llm: Some(LlmSuggestion {
                    action: "release_to_queue".to_string(),
                    confidence: 0.8,
                    diagnosis: "d".to_string(),
                }),
                ..facts()
            },
        ];
        for record in outcomes {
            let decision = decide(&record);
            let output = serde_json::to_value(&decision).unwrap();
            crate::sop::schema::validate_value(&schema, &output).unwrap_or_else(|error| {
                panic!("{decision:?} violates the declared schema: {error}")
            });
        }
    }
}
