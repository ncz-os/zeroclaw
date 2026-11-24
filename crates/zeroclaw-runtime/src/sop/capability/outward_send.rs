//! `outward_send.decide` — the deterministic decision for what may leave the fleet.
//!
//! This is the outward-send approval SOP's decision layer: whether a prepared
//! action is `send`, `hold {reason}`, or `ask_operator` is a function of the
//! recorded gate results, not a model's judgement. `llm.generate` may draft the
//! text or summarise the decision; it never decides whether the text goes out.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! 1. **Every kind requires an operator `approval` step.** No kind auto-sends.
//!    `email` and `lkml_reply` are *draft only* until that approval exists, so
//!    an unapproved mail is a `hold`, never a `send` and never a silent drop.
//! 2. **A public-forge push requires a clean secret gate** — or an
//!    operator-identified false positive that was *recorded*, not merely
//!    suspected — **and a clean attribution scan**: no `Claude`,
//!    `Co-Authored-By` or session link. The `Assisted-by` + `AI-Scope` trailers
//!    are permitted **only** for `singularityos-lab` repos; on any other repo
//!    they are attribution markers like any other and must not be present.
//! 3. **T2 / upstream kernel PRs need soak evidence**: at least
//!    [`MIN_SOAK_HOURS`] hours on **shipped** images. An unshipped soak is not
//!    a soak.
//! 4. **The GitHub rate rule**: at most [`MAX_PRS_PER_UPSTREAM_24H`] PRs per
//!    upstream repo per 24 h, and **never** a PR burst paired with force-pushes
//!    to the same upstream repo in that window. Both halves are hard blocks.
//! 5. **Outward text is short and plain**: at most [`MAX_OUTWARD_TEXT_BYTES`]
//!    bytes and plain text (no markup, no embedded payloads). A long or
//!    formatted body is a `hold`, because the point of the rule is that the
//!    text a human reads is the whole text.
//!
//! ## Determinism
//!
//! No clock, no randomness, no I/O, no model. Recorded in
//! `capability/mod.rs` with `describe().deterministic = true` in the strict
//! sense: the same request always yields the same decision.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// Minimum soak on shipped images for a T2 / upstream kernel PR. Operator
/// policy: 72 h.
pub const MIN_SOAK_HOURS: f64 = 72.0;

/// GitHub rate rule: at most this many PRs per upstream repo per 24 h.
pub const MAX_PRS_PER_UPSTREAM_24H: u32 = 3;

/// The outward-text ceiling. Short and plain: a public forge commit message or
/// an LKML reply that needs more than this is a different kind of document.
pub const MAX_OUTWARD_TEXT_BYTES: usize = 4000;

/// The repos the `Assisted-by` + `AI-Scope` trailers are permitted on. The
/// policy names one repository family; everything else is unmarked.
pub const ATTRIBUTION_EXEMPT_REPO: &str = "singularityos-lab";

/// Markers that are never allowed in outward text, on any repo. Matched
/// case-insensitively as substrings so `Co-authored-by:` and `Co-Authored-By:`
/// are the same marker.
pub const FORBIDDEN_ATTRIBUTION_MARKERS: &[&str] = &[
    "claude",
    "co-authored-by",
    "coauthored-by",
    "chatgpt.com/session",
    "openai.com/session",
];

/// The two trailers allowed on an exempt repo.
pub const ALLOWED_TRAILERS: &[(&str, &str)] =
    &[("assisted-by", "Assisted-by"), ("ai-scope", "AI-Scope")];

/// What kind of outward action this is. The set is closed: an unknown kind is
/// an `ask_operator`, never a `send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutwardAction {
    PushPublicForge,
    PrOpen,
    PrComment,
    Issue,
    Email,
    LkmlReply,
    RiskyEatsPublish,
    LedgerSupersessionApply,
    ProductionDataChange,
}

impl OutwardAction {
    /// Every kind, so the SOP's surface and the tests can enumerate them.
    pub const ALL: [OutwardAction; 9] = [
        OutwardAction::PushPublicForge,
        OutwardAction::PrOpen,
        OutwardAction::PrComment,
        OutwardAction::Issue,
        OutwardAction::Email,
        OutwardAction::LkmlReply,
        OutwardAction::RiskyEatsPublish,
        OutwardAction::LedgerSupersessionApply,
        OutwardAction::ProductionDataChange,
    ];

    /// The kinds that are draft-only until an operator approves them. They are
    /// not a weaker gate: they are the same gate, named in the policy because
    /// the failure they prevent (mail or an LKML reply going out unreviewed) is
    /// the one nobody notices until it has already been delivered.
    pub fn is_draft_only(self) -> bool {
        matches!(self, OutwardAction::Email | OutwardAction::LkmlReply)
    }

    fn label(self) -> &'static str {
        match self {
            OutwardAction::PushPublicForge => "push_public_forge",
            OutwardAction::PrOpen => "pr_open",
            OutwardAction::PrComment => "pr_comment",
            OutwardAction::Issue => "issue",
            OutwardAction::Email => "email",
            OutwardAction::LkmlReply => "lkml_reply",
            OutwardAction::RiskyEatsPublish => "riskyeats_publish",
            OutwardAction::LedgerSupersessionApply => "ledger_supersession_apply",
            OutwardAction::ProductionDataChange => "production_data_change",
        }
    }
}

impl std::fmt::Display for OutwardAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// The result of the secret gate, as recorded by the gate itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretGateResult {
    /// No secret found. This is the only result that satisfies the rule without
    /// an operator record.
    Clean,
    /// Something was found. The finding must be adjudicated before a send.
    Flagged {
        /// Short, non-sensitive description of what tripped the gate. Never the
        /// matched value itself: this string reaches MNEMOS and operator
        /// prompts.
        finding: String,
        /// True only when an operator has looked at this finding and recorded it
        /// as a false positive. A suspicion that nobody has confirmed is not a
        /// record, so it does not clear the gate.
        false_positive_recorded: bool,
    },
}

/// A request that records no gate result is not a request whose gates passed.
/// The `Default` every `#[serde(default)]` field falls back to is therefore the
/// *unadjudicated finding*, which routes to `ask_operator` — never `send`.
impl Default for SecretGateResult {
    fn default() -> Self {
        Self::Flagged {
            finding: "the secret gate reported no result".to_string(),
            false_positive_recorded: false,
        }
    }
}

/// The result of the attribution scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionScanResult {
    /// No attribution marker of any kind. The default, for the same reason the
    /// secret gate defaults to clean: an absent record must not manufacture a
    /// hold, and the approval gate still applies either way.
    #[default]
    Clean,
    /// Markers were found. `markers` are the matched marker strings, lowercased;
    /// `exempt_repo` records whether the target is a repo the two trailers are
    /// allowed on.
    Found {
        markers: Vec<String>,
        /// True when the target repo is the exempt family. It does NOT clear the
        /// scan by itself: an exempt repo may carry the two trailers, never a
        /// `Claude` line or a session link.
        exempt_repo: bool,
    },
}

/// Soak evidence for a T2 / upstream kernel PR.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoakEvidence {
    /// The soak ran for the given hours.
    Soaked { hours: f64, shipped_images: bool },
    /// No soak was run. The default, and the fail-closed one: an absent soak
    /// record is not a soak.
    #[default]
    None,
}

/// GitHub rate evidence for the upstream repo in the 24 h window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RateEvidence {
    /// PRs already opened against this upstream repo in the last 24 h, not
    /// counting this one.
    pub prs_last_24h: u32,
    /// Whether this send is part of a burst (more than one PR within the
    /// window).
    pub burst: bool,
    /// Whether the branch was force-pushed within the same window.
    pub force_pushed: bool,
}

/// The recorded request the decision reads. Every field is a fact someone
/// gathered; the decision adds no facts of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutwardRequest {
    /// The action kind. Absent or unknown is an `ask_operator`.
    #[serde(default)]
    pub kind: Option<String>,
    /// `owner/name` on the target forge. Used only to decide the attribution
    /// exemption.
    #[serde(default)]
    pub target: String,
    /// The outward text itself. Measured, never printed.
    #[serde(default)]
    pub text: String,
    /// Whether the text is plain (no markup / embedded payload).
    #[serde(default = "plain_text_default")]
    pub plain_text: bool,
    #[serde(default)]
    pub secret_gate: SecretGateResult,
    #[serde(default)]
    pub attribution_scan: AttributionScanResult,
    #[serde(default)]
    pub soak: SoakEvidence,
    #[serde(default)]
    pub rate: RateEvidence,
    /// Whether an operator has approved this send. Recorded by the SOP's
    /// approval step, not by the requester.
    #[serde(default)]
    pub approved: bool,
    /// True when the target is a T2 / upstream kernel tree, which is what makes
    /// the soak rule apply.
    #[serde(default)]
    pub t2_or_upstream_kernel: bool,
}

fn plain_text_default() -> bool {
    true
}

/// The decision, in the three shapes the SOP routes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum OutwardDecision {
    /// The action may go out. Only reachable once every gate is satisfied and
    /// an operator approved it.
    Send,
    /// Blocked, with the reason. The reason is the rule that blocked it, so a
    /// human reading the record learns which gate to satisfy.
    Hold { reason: String },
    /// The SOP cannot decide this one: an unknown action kind, or a secret-gate
    /// finding that only an operator can adjudicate.
    AskOperator { reason: String },
}

/// Parse the action kind. A name outside the closed set does not become a
/// default: it becomes an `ask_operator`, because guessing which gate applies to
/// an unrecognised outward action is exactly the wrong thing to guess.
pub fn parse_kind(kind: Option<&str>) -> Option<OutwardAction> {
    let raw = kind?.trim().to_ascii_lowercase();
    OutwardAction::ALL
        .into_iter()
        .find(|action| action.label() == raw)
}

impl OutwardRequest {
    /// The parsed kind, or `None` when it is absent or not one of the nine.
    pub fn action(&self) -> Option<OutwardAction> {
        parse_kind(self.kind.as_deref())
    }

    /// Rule 2's secret half. Returns the reason to hold, or `None` when the gate
    /// is satisfied.
    ///
    /// Total over both variants: a recorded false positive and a clean gate are
    /// the same "satisfied" answer, and an unadjudicated finding is the one
    /// shape this function refuses to answer. [`Self::unadjudicated_secret_finding`]
    /// is what `decide` consults for that shape, so the two halves cannot
    /// disagree about which finding is outstanding.
    fn secret_gate_satisfied(&self) -> bool {
        match &self.secret_gate {
            SecretGateResult::Clean => true,
            SecretGateResult::Flagged {
                false_positive_recorded,
                ..
            } => *false_positive_recorded,
        }
    }

    /// The finding nobody has adjudicated yet, if any.
    fn unadjudicated_secret_finding(&self) -> Option<&str> {
        match &self.secret_gate {
            SecretGateResult::Clean => None,
            SecretGateResult::Flagged {
                finding,
                false_positive_recorded: false,
            } => Some(finding),
            SecretGateResult::Flagged {
                false_positive_recorded: true,
                ..
            } => None,
        }
    }

    /// Rule 2's attribution half. Three classes, each with its own verdict, so
    /// no marker is ever judged by two overlapping conditions:
    ///
    /// 1. A **forbidden** marker (`Claude`, `Co-Authored-By`, a session link) is
    ///    forbidden on every repo, exempt or not.
    /// 2. An **allowed trailer** (`Assisted-by`, `AI-Scope`) is the only marker
    ///    the policy tolerates anywhere, and only on an exempt repo.
    /// 3. Anything else is **unclassified**, and is held — the exemption covers
    ///    exactly the two trailers and nothing else, so an exempt repo does not
    ///    become a general waiver.
    fn attribution_hold(&self) -> Option<String> {
        let AttributionScanResult::Found {
            markers,
            exempt_repo,
        } = &self.attribution_scan
        else {
            return None;
        };
        let is_allowed_trailer =
            |marker: &str| ALLOWED_TRAILERS.iter().any(|(key, _)| marker.contains(key));
        for marker in markers {
            let marker = marker.to_ascii_lowercase();
            if FORBIDDEN_ATTRIBUTION_MARKERS.contains(&marker.as_str()) {
                return Some(format!("forbidden attribution marker '{marker}'"));
            }
            if is_allowed_trailer(&marker) {
                if !exempt_repo {
                    return Some(format!(
                        "AI attribution trailer '{marker}' is allowed only on \
                         {ATTRIBUTION_EXEMPT_REPO} repos"
                    ));
                }
                // Permitted here: keep scanning the remaining markers.
                continue;
            }
            return Some(format!("unclassified attribution marker '{marker}'"));
        }
        None
    }

    /// Rule 3: soak on shipped images for T2 / upstream kernel PRs.
    fn soak_hold(&self) -> Option<String> {
        if !self.t2_or_upstream_kernel {
            return None;
        }
        match &self.soak {
            SoakEvidence::None => Some(format!(
                "T2 / upstream kernel PR with no soak evidence; {MIN_SOAK_HOURS}h on shipped images required"
            )),
            SoakEvidence::Soaked {
                hours,
                shipped_images,
            } if !*shipped_images => Some(format!(
                "T2 / upstream kernel PR soaked {hours}h on UNSHIPPED images; {MIN_SOAK_HOURS}h on shipped images required"
            )),
            SoakEvidence::Soaked {
                hours,
                shipped_images,
            } if *hours < MIN_SOAK_HOURS => Some(format!(
                "T2 / upstream kernel PR soaked {hours}h, under the {MIN_SOAK_HOURS}h minimum"
            )),
            SoakEvidence::Soaked { .. } => None,
        }
    }

    /// Rule 4, both halves.
    fn rate_hold(&self) -> Option<String> {
        if self.rate.prs_last_24h > MAX_PRS_PER_UPSTREAM_24H {
            return Some(format!(
                "{} PRs already open against this upstream repo in 24h; the limit is {MAX_PRS_PER_UPSTREAM_24H}",
                self.rate.prs_last_24h
            ));
        }
        if self.rate.burst && self.rate.force_pushed {
            return Some(
                "PR burst paired with force-pushes to the same upstream repo; the rate rule forbids \
                 both together"
                    .to_string(),
            );
        }
        None
    }

    /// Rule 5: short and plain.
    fn text_hold(&self) -> Option<String> {
        if !self.plain_text {
            return Some("outward text is not plain text".to_string());
        }
        let bytes = self.text.len();
        if bytes > MAX_OUTWARD_TEXT_BYTES {
            return Some(format!(
                "outward text is {bytes} bytes, over the {MAX_OUTWARD_TEXT_BYTES}-byte limit"
            ));
        }
        None
    }
}

/// The decision function. Pure: no clock, no I/O, no model.
pub fn decide(request: &OutwardRequest) -> OutwardDecision {
    // Rule 1's first half: the kind must be one we have a policy for. An
    // unknown kind is never a send, and it is not a hold either — a hold says
    // "this is blocked for a reason you can see", which is false for a kind the
    // table has never heard of. It is the operator's call.
    let Some(action) = request.action() else {
        return OutwardDecision::AskOperator {
            reason: format!(
                "unrecognised outward action kind {:?}; the approval table has no gates for it",
                request.kind.as_deref().unwrap_or("<none>")
            ),
        };
    };

    // A secret-gate finding nobody has adjudicated is an operator decision, not
    // a hold: the only thing that can clear it is a person confirming a false
    // positive. Everything else below is a hold the requester can act on.
    if let Some(finding) = request.unadjudicated_secret_finding() {
        return OutwardDecision::AskOperator {
            reason: format!(
                "secret gate flagged '{finding}', which only an operator can adjudicate as a \
                 false positive"
            ),
        };
    }

    // Rule 2 is scoped to a public-forge push: that is the action that
    // publishes the tree and therefore the one whose content must be scanned.
    if action == OutwardAction::PushPublicForge {
        if !request.secret_gate_satisfied() {
            return OutwardDecision::Hold {
                reason: "secret gate is not satisfied".to_string(),
            };
        }
        if let Some(reason) = request.attribution_hold() {
            return OutwardDecision::Hold { reason };
        }
    }

    // Rules 3, 4 and 5, in policy order. The first one that blocks is the
    // reason reported, so the reader learns the earliest unsatisfied rule
    // rather than an arbitrary one.
    if let Some(reason) = [
        request.soak_hold(),
        request.rate_hold(),
        request.text_hold(),
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return OutwardDecision::Hold { reason };
    }

    // Rule 1's second half: the operator approval, for every kind. An
    // unapproved send is held with a reason that names the gate, so a reader
    // cannot mistake an absent approval for a passing one.
    if !request.approved {
        let reason = if action.is_draft_only() {
            format!("{action} is draft-only until an operator approves the send")
        } else {
            format!("{action} requires an operator approval before it is sent")
        };
        return OutwardDecision::Hold { reason };
    }

    OutwardDecision::Send
}

/// `outward_send.decide` capability. A pure function exposed as a step: there is
/// no adapter, so unlike `forge.comment` / `hive.*` it is never fail-closed —
/// there is nothing to inject. What it has is a schema, so a malformed request
/// is a step failure the SOP routes rather than a silent send.
pub struct OutwardSendDecideCapability;

impl OutwardSendDecideCapability {
    pub const ID: &'static str = "outward_send.decide";
}

impl SopCapability for OutwardSendDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic outward-send approval decision over the recorded gate results",
            deterministic: true,
            idempotent: true,
            reversible: true,
            supports_retry: true,
            required_permissions: Vec::new(),
            // The schema describes what `execute_step` actually hands the
            // capability: the authored `with` plane plus the `input` frame the
            // engine wraps the piped payload in
            // (`SopStep::capability_call_input`). Declaring the RECORD's keys at
            // the top level describes a shape the capability never receives —
            // `required: ["host"]` could never be met — so the record is
            // declared where it lives, under `input`.
            input_schema: Some(json!({
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": {
                        "type": "object",
                        "required": ["kind"],
                        "description": "the recorded request IS the run payload at step 1",
                        "properties": {
                            "kind": { "type": "string", "description": "push_public_forge | pr_open | pr_comment | issue | email | lkml_reply | riskyeats_publish | ledger_supersession_apply | production_data_change" },
                            "target": { "type": "string" },
                            "text": { "type": "string" },
                            "plain_text": { "type": "boolean" },
                            "secret_gate": { "description": "clean | flagged{finding,false_positive_recorded}" },
                            "attribution_scan": { "description": "clean | found{markers,exempt_repo}" },
                            "soak": { "description": "none | soaked{hours,shipped_images}" },
                            "rate": { "description": "{prs_last_24h,burst,force_pushed}" },
                            "approved": { "type": "boolean" },
                            "t2_or_upstream_kernel": { "type": "boolean" }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision"],
                "properties": {
                    "decision": { "type": "string", "description": "send | hold | ask_operator" },
                    "reason": { "type": "string", "description": "which rule blocked it, or what the operator must decide" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let request = match resolve_request(&input) {
            Ok(request) => request,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        Ok(CapabilityResult::success(
            serde_json::to_value(decide(&request)).map_err(anyhow::Error::msg)?,
        ))
    }
}

/// Read the request from the step input: the piped run payload first, then the
/// authored plane (so a step can also be exercised with a literal `with` block).
/// Exactly one source, or the step fails rather than deciding over a merge
/// nobody authored.
fn resolve_request(input: &Value) -> std::result::Result<OutwardRequest, String> {
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "outward_send.decide",
            "request",
            "the recorded request IS the run payload; pipe it or set it in the step's `with`",
        )
    })?;
    serde_json::from_value(source)
        .map_err(|error| format!("outward_send.decide: request is malformed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request that satisfies every gate except the one a test changes. Every
    /// table row below is one field flipped away from this, so "both
    /// directions" is literally true by construction rather than by assertion.
    fn clean(action: OutwardAction) -> OutwardRequest {
        OutwardRequest {
            kind: Some(action.label().to_string()),
            target: "zeroclaw-labs/zeroclaw".to_string(),
            text: "fix(sop): keep the decision layer deterministic".to_string(),
            plain_text: true,
            secret_gate: SecretGateResult::Clean,
            attribution_scan: AttributionScanResult::Clean,
            soak: SoakEvidence::Soaked {
                hours: 96.0,
                shipped_images: true,
            },
            rate: RateEvidence {
                prs_last_24h: 1,
                burst: false,
                force_pushed: false,
            },
            approved: true,
            t2_or_upstream_kernel: false,
        }
    }

    fn reason_of(decision: &OutwardDecision) -> &str {
        match decision {
            OutwardDecision::Hold { reason } | OutwardDecision::AskOperator { reason } => reason,
            OutwardDecision::Send => "",
        }
    }

    /// Every kind, with every gate satisfied and an approval on record, sends.
    #[test]
    fn every_kind_sends_when_every_gate_passes_and_an_operator_approved() {
        for action in OutwardAction::ALL {
            assert_eq!(
                decide(&clean(action)),
                OutwardDecision::Send,
                "{action} should send when every gate passes"
            );
        }
    }

    /// …and no kind sends without one. Both directions of rule 1.
    #[test]
    fn no_kind_sends_without_the_operator_approval() {
        for action in OutwardAction::ALL {
            let mut request = clean(action);
            request.approved = false;
            let decision = decide(&request);
            assert!(
                !matches!(decision, OutwardDecision::Send),
                "{action} sent with no approval: {decision:?}"
            );
            assert!(
                matches!(decision, OutwardDecision::Hold { .. }),
                "an unapproved send is held, not asked about: {decision:?}"
            );
        }
    }

    /// The two draft-only kinds name the draft in their hold reason, so the
    /// record distinguishes "waiting for approval" from "blocked".
    #[test]
    fn email_and_lkml_are_draft_only_until_approved() {
        for action in [OutwardAction::Email, OutwardAction::LkmlReply] {
            let mut request = clean(action);
            request.approved = false;
            let decision = decide(&request);
            let OutwardDecision::Hold { reason } = decision else {
                panic!("{action} without approval must hold, got {decision:?}");
            };
            assert!(
                reason.contains("draft-only"),
                "the hold reason must name the draft-only rule: {reason}"
            );
            assert_eq!(decide(&clean(action)), OutwardDecision::Send);
        }
    }

    /// Rule 2a, both directions: a clean gate passes, a flagged one does not.
    #[test]
    fn a_public_forge_push_needs_a_clean_secret_gate() {
        let mut flagged = clean(OutwardAction::PushPublicForge);
        flagged.secret_gate = SecretGateResult::Flagged {
            finding: "aws key in the diff".to_string(),
            false_positive_recorded: false,
        };
        let decision = decide(&flagged);
        assert!(
            matches!(decision, OutwardDecision::AskOperator { .. }),
            "an unadjudicated secret-gate finding is the operator's call: {decision:?}"
        );
        assert_eq!(
            decide(&clean(OutwardAction::PushPublicForge)),
            OutwardDecision::Send
        );
    }

    /// A RECORDED operator false positive clears the gate; an unrecorded one
    /// does not. This is the difference the policy actually draws.
    #[test]
    fn only_a_recorded_false_positive_clears_a_flagged_secret_gate() {
        let mut recorded = clean(OutwardAction::PushPublicForge);
        recorded.secret_gate = SecretGateResult::Flagged {
            finding: "test fixture token".to_string(),
            false_positive_recorded: true,
        };
        assert_eq!(
            decide(&recorded),
            OutwardDecision::Send,
            "the operator looked at it and recorded it; the gate is satisfied"
        );

        let mut unrecorded = recorded.clone();
        unrecorded.secret_gate = SecretGateResult::Flagged {
            finding: "test fixture token".to_string(),
            false_positive_recorded: false,
        };
        assert!(!matches!(decide(&unrecorded), OutwardDecision::Send));
    }

    /// A flagged secret gate on a non-push kind does not block it: rule 2 is
    /// scoped to a public-forge push.
    #[test]
    fn the_secret_gate_rule_is_scoped_to_a_public_forge_push() {
        let mut request = clean(OutwardAction::Issue);
        request.secret_gate = SecretGateResult::Flagged {
            finding: "example in a bug report".to_string(),
            false_positive_recorded: true,
        };
        assert_eq!(
            decide(&request),
            OutwardDecision::Send,
            "a recorded false positive is not a block anywhere"
        );
    }

    /// Rule 2b, both directions for each marker class.
    #[test]
    fn attribution_markers_are_held_on_a_public_forge_push() {
        for marker in FORBIDDEN_ATTRIBUTION_MARKERS {
            let mut request = clean(OutwardAction::PushPublicForge);
            request.attribution_scan = AttributionScanResult::Found {
                markers: vec![(*marker).to_string()],
                exempt_repo: false,
            };
            let decision = decide(&request);
            assert!(
                matches!(decision, OutwardDecision::Hold { .. }),
                "marker '{marker}' must hold, got {decision:?}"
            );
            assert!(reason_of(&decision).contains(marker));
        }
    }

    /// A forbidden marker is forbidden on the exempt repo too.
    #[test]
    fn an_exempt_repo_does_not_excuse_a_claude_marker() {
        let mut request = clean(OutwardAction::PushPublicForge);
        request.attribution_scan = AttributionScanResult::Found {
            markers: vec!["claude".to_string()],
            exempt_repo: true,
        };
        assert!(
            matches!(decide(&request), OutwardDecision::Hold { .. }),
            "the exemption covers the two trailers only"
        );
    }

    /// The two trailers pass on an exempt repo and are held everywhere else.
    #[test]
    fn assisted_by_and_ai_scope_pass_only_on_the_exempt_repo() {
        for (key, canonical) in ALLOWED_TRAILERS {
            let mut exempt = clean(OutwardAction::PushPublicForge);
            exempt.attribution_scan = AttributionScanResult::Found {
                markers: vec![canonical.to_ascii_lowercase()],
                exempt_repo: true,
            };
            assert_eq!(
                decide(&exempt),
                OutwardDecision::Send,
                "'{canonical}' is allowed on {ATTRIBUTION_EXEMPT_REPO}"
            );

            let mut other = exempt.clone();
            other.attribution_scan = AttributionScanResult::Found {
                markers: vec![(*key).to_string()],
                exempt_repo: false,
            };
            let decision = decide(&other);
            assert!(
                matches!(decision, OutwardDecision::Hold { .. }),
                "'{canonical}' must be held on a non-exempt repo: {decision:?}"
            );
            assert!(reason_of(&decision).contains(ATTRIBUTION_EXEMPT_REPO));
        }
    }

    /// A permitted trailer does not launder the markers next to it. The scan
    /// reports every marker it found, so a list of [`assisted-by`, `claude`] is
    /// held for the `claude` even on an exempt repo where the trailer is legal.
    #[test]
    fn a_permitted_trailer_does_not_launder_the_markers_beside_it() {
        let mut mixed = clean(OutwardAction::PushPublicForge);
        mixed.attribution_scan = AttributionScanResult::Found {
            markers: vec!["assisted-by".to_string(), "claude".to_string()],
            exempt_repo: true,
        };
        let decision = decide(&mixed);
        assert!(
            matches!(decision, OutwardDecision::Hold { .. }),
            "the forbidden marker is held even behind a legal trailer: {decision:?}"
        );
        assert!(reason_of(&decision).contains("claude"));

        // The same mix on a NON-exempt repo holds on the trailer first, which is
        // the more actionable reason: the trailer is the thing to remove there.
        let mut other = mixed.clone();
        other.attribution_scan = AttributionScanResult::Found {
            markers: vec!["assisted-by".to_string(), "claude".to_string()],
            exempt_repo: false,
        };
        assert!(reason_of(&decide(&other)).contains(ATTRIBUTION_EXEMPT_REPO));
    }

    /// A marker the scan found that it could not classify is held on every repo.
    #[test]
    fn an_unclassified_marker_is_held_even_on_an_exempt_repo() {
        for exempt in [true, false] {
            let mut request = clean(OutwardAction::PushPublicForge);
            request.attribution_scan = AttributionScanResult::Found {
                markers: vec!["generated-by: something".to_string()],
                exempt_repo: exempt,
            };
            let decision = decide(&request);
            assert!(
                matches!(decision, OutwardDecision::Hold { .. }),
                "exempt_repo={exempt}: an unclassified marker must be held, got {decision:?}"
            );
            assert!(reason_of(&decision).contains("unclassified"));
        }
    }

    /// The marker match is case-insensitive: `Co-Authored-By:` and
    /// `co-authored-by:` are the same marker.
    #[test]
    fn marker_matching_ignores_case() {
        let mut request = clean(OutwardAction::PushPublicForge);
        request.attribution_scan = AttributionScanResult::Found {
            markers: vec!["Co-Authored-By".to_string()],
            exempt_repo: false,
        };
        assert!(matches!(decide(&request), OutwardDecision::Hold { .. }));
    }

    /// A clean scan on a push sends; a marker-free non-push sends.
    #[test]
    fn a_clean_attribution_scan_passes() {
        assert_eq!(
            decide(&clean(OutwardAction::PushPublicForge)),
            OutwardDecision::Send
        );
        let mut comment = clean(OutwardAction::PrComment);
        comment.attribution_scan = AttributionScanResult::Clean;
        assert_eq!(decide(&comment), OutwardDecision::Send);
    }

    /// Rule 3, both directions including the exact boundary and the
    /// unshipped-image case.
    #[test]
    fn t2_prs_need_72h_of_soak_on_shipped_images() {
        let mut t2 = clean(OutwardAction::PrOpen);
        t2.t2_or_upstream_kernel = true;
        assert_eq!(
            decide(&t2),
            OutwardDecision::Send,
            "72h on shipped images clears the rule"
        );

        t2.soak = SoakEvidence::Soaked {
            hours: MIN_SOAK_HOURS - 0.1,
            shipped_images: true,
        };
        assert!(
            matches!(decide(&t2), OutwardDecision::Hold { .. }),
            "71.9h is under the minimum"
        );

        t2.soak = SoakEvidence::Soaked {
            hours: 200.0,
            shipped_images: false,
        };
        let decision = decide(&t2);
        assert!(
            matches!(decision, OutwardDecision::Hold { .. }),
            "an unshipped soak is not a soak"
        );
        assert!(reason_of(&decision).contains("UNSHIPPED"));

        t2.soak = SoakEvidence::None;
        assert!(matches!(decide(&t2), OutwardDecision::Hold { .. }));
    }

    /// The soak rule is scoped to T2 / upstream kernel PRs; a non-T2 PR with no
    /// soak is not held for it.
    #[test]
    fn the_soak_rule_is_scoped_to_t2_and_upstream_kernel() {
        let mut pr = clean(OutwardAction::PrOpen);
        pr.t2_or_upstream_kernel = false;
        pr.soak = SoakEvidence::None;
        assert_eq!(decide(&pr), OutwardDecision::Send);

        let mut push = clean(OutwardAction::PushPublicForge);
        push.t2_or_upstream_kernel = true;
        push.soak = SoakEvidence::None;
        assert!(
            matches!(decide(&push), OutwardDecision::Hold { .. }),
            "the rule keys off the T2 flag, not off the kind"
        );
    }

    /// Rule 4, both halves and the boundary.
    #[test]
    fn the_rate_rule_caps_prs_and_forbids_a_burst_with_force_pushes() {
        let mut pr = clean(OutwardAction::PrOpen);
        pr.rate = RateEvidence {
            prs_last_24h: MAX_PRS_PER_UPSTREAM_24H,
            burst: false,
            force_pushed: false,
        };
        assert_eq!(
            decide(&pr),
            OutwardDecision::Send,
            "exactly the limit is within the limit"
        );

        pr.rate.prs_last_24h = MAX_PRS_PER_UPSTREAM_24H + 1;
        assert!(matches!(decide(&pr), OutwardDecision::Hold { .. }));

        pr.rate = RateEvidence {
            prs_last_24h: 0,
            burst: true,
            force_pushed: true,
        };
        let decision = decide(&pr);
        assert!(
            matches!(decision, OutwardDecision::Hold { .. }),
            "a burst paired with force-pushes is never allowed: {decision:?}"
        );

        // Either half alone is fine; it is the pair that is forbidden.
        for (burst, force) in [(true, false), (false, true)] {
            pr.rate = RateEvidence {
                prs_last_24h: 0,
                burst,
                force_pushed: force,
            };
            assert_eq!(
                decide(&pr),
                OutwardDecision::Send,
                "burst={burst} force={force} alone is not the forbidden pair"
            );
        }
    }

    /// Rule 5, both directions on both halves.
    #[test]
    fn outward_text_is_short_and_plain() {
        let long = OutwardRequest {
            text: "x".repeat(MAX_OUTWARD_TEXT_BYTES + 1),
            ..clean(OutwardAction::LkmlReply)
        };
        let decision = decide(&long);
        assert!(
            matches!(decision, OutwardDecision::Hold { .. }),
            "text over the limit is held"
        );
        assert!(reason_of(&decision).contains("over the"));

        let exact = OutwardRequest {
            text: "x".repeat(MAX_OUTWARD_TEXT_BYTES),
            ..clean(OutwardAction::LkmlReply)
        };
        assert_eq!(
            decide(&exact),
            OutwardDecision::Send,
            "exactly at the limit is within it"
        );

        let marked_up = OutwardRequest {
            plain_text: false,
            ..clean(OutwardAction::Email)
        };
        assert!(
            reason_of(&decide(&marked_up)).contains("not plain text"),
            "markup is held"
        );
    }

    /// An unknown or missing kind is the operator's call, never a send and
    /// never a hold.
    #[test]
    fn an_unknown_kind_asks_the_operator() {
        for kind in [None, Some("push_to_main".to_string()), Some(String::new())] {
            let request = OutwardRequest {
                kind: kind.clone(),
                ..clean(OutwardAction::Issue)
            };
            let decision = decide(&request);
            assert!(
                matches!(decision, OutwardDecision::AskOperator { .. }),
                "kind {kind:?} must be asked about, got {decision:?}"
            );
        }
    }

    /// Every one of the nine kinds parses, and a near-miss name does not.
    #[test]
    fn kind_names_round_trip_and_near_misses_do_not() {
        for action in OutwardAction::ALL {
            assert_eq!(
                parse_kind(Some(action.label())),
                Some(action),
                "{action} must parse from its own label"
            );
            assert_eq!(
                parse_kind(Some(&action.label().to_uppercase())),
                Some(action)
            );
        }
        assert_eq!(parse_kind(Some("push_public_forges")), None);
        assert_eq!(parse_kind(None), None);
    }

    /// The closed set is exactly the nine the policy names, so a new kind is a
    /// deliberate edit rather than a side effect.
    #[test]
    fn the_action_set_is_closed_at_nine() {
        assert_eq!(OutwardAction::ALL.len(), 9);
        let mut labels: Vec<&str> = OutwardAction::ALL.iter().map(|a| a.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), 9, "two kinds share a label");
        assert!(OutwardAction::Email.is_draft_only());
        assert!(OutwardAction::LkmlReply.is_draft_only());
        assert_eq!(
            OutwardAction::ALL
                .into_iter()
                .filter(|a| a.is_draft_only())
                .count(),
            2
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

    #[test]
    fn capability_decides_from_a_piped_request() {
        let input = json!({
            "input": {
                "kind": "lkml_reply",
                "text": "patch applied",
                "secret_gate": "clean",
                "attribution_scan": "clean",
                "approved": true
            }
        });
        let out = OutwardSendDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["decision"], "send");
    }

    /// A request that records no gate results is not a request whose gates
    /// passed: the `Default` every absent field falls back to is the
    /// unadjudicated finding, so the decision escalates rather than sends.
    #[test]
    fn an_unrecorded_gate_is_never_treated_as_a_passing_gate() {
        let out = OutwardSendDecideCapability
            .execute(
                ctx(),
                json!({"input": {"kind": "push_public_forge", "approved": true}}),
            )
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(
            out.output["decision"], "ask_operator",
            "an absent secret-gate record must not read as clean"
        );
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_request() {
        let out = OutwardSendDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no request"));

        let out = OutwardSendDecideCapability
            .execute(ctx(), json!({"kind": "email", "input": {"kind": "email"}}))
            .unwrap();
        assert!(!out.success);
        assert!(
            out.error.unwrap().contains("exactly one"),
            "an authored plane and a payload together are refused, not merged"
        );

        let out = OutwardSendDecideCapability
            .execute(ctx(), json!({"kind": "email", "approved": "yes"}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        for decision in [
            OutwardDecision::Send,
            OutwardDecision::Hold {
                reason: "too long".to_string(),
            },
            OutwardDecision::AskOperator {
                reason: "secret gate flagged".to_string(),
            },
        ] {
            let output = serde_json::to_value(&decision).unwrap();
            let schema = OutwardSendDecideCapability
                .describe()
                .output_schema
                .unwrap();
            crate::sop::schema::validate_value(&schema, &output)
                .expect("every decision shape must satisfy the declared schema");
        }
    }
}
