//! `review.decide` — the deterministic escalation decision for a review SOP.
//!
//! This is the "business logic belongs in the SOP" half of the spike: the SOP
//! decides **whether to approve, run another round, escalate a rung, or ask the
//! operator**, and that decision is a pure function of the review history — not
//! a model's judgement. A model may summarise the history for a human
//! (`llm.generate`), but the branch the run takes is computed here.
//!
//! ## The policy, encoded exactly
//!
//! 1. **A failed, empty, truncated or partial review is never an approval.** A
//!    round is complete only when it returned at least as many reviewer results
//!    as the panel it dispatched, none of them `failed`, and it was not marked
//!    truncated. An incomplete round can only ever produce another round or an
//!    escalation.
//! 2. **Approval needs structured approve verdicts from at least two model
//!    families** (`nvidia/nemotron`, `google/gemma`, `minimax`, `deepseek`,
//!    `openai/codex`, `qwen`) **in the latest complete round**, with no open
//!    blocking finding in it — OR one Codex approve when Codex was reached by
//!    escalation (operator 2026-10-22). Two families must agree *in the same
//!    round*: an approve from round 2 plus an approve from round 5 is not
//!    evidence that the code in front of round 5 was approved.
//! 3. **The ladder** is local (`qwen38` + `gemma4-31b`) → MiniMax-M3.1-Flash
//!    with `deepseek-flash` (DeepSeek only when not at its price peak) →
//!    MiniMax-M3 → Codex `gpt-6-sol`. The Codex rung is never dispatched by
//!    `NextRound`: reaching it is always an `Escalate`, which the SOP routes
//!    through an operator `approval` step first.
//! 4. **Non-convergence** escalates one rung: three consecutive rounds that
//!    each raise a blocking finding not raised before, while every blocking
//!    finding of each of the two preceding rounds was disproved or fixed. A
//!    `deferred` blocking finding does not count as resolved — it is still
//!    unaccounted for. The same escalation fires after a rung has returned two
//!    failed / unparseable rounds.
//! 5. At the top of the ladder the function stops escalating and returns
//!    `ask_operator` with the reason, so the ladder can never loop.
//!
//! ## Determinism
//!
//! No clock, no randomness, no I/O, no model: the same history always yields the
//! same decision. `capability/mod.rs` registers it with `describe().deterministic
//! = true`, which is true here in the strict sense, not just the engine sense.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// The single review model that may approve alone. Operator policy 2026-10-22.
const CODEX_MODEL: &str = "gpt-6-sol";

/// Severities that block. Anything below is advisory: it is recorded and it does
/// not hold a run open.
const BLOCKING_SEVERITIES: &[&str] = &["critical", "high"];

/// A rung of the escalation ladder, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rung {
    /// `qwen38` + `gemma4-31b`.
    Local,
    /// MiniMax-M3.1-Flash, plus `deepseek-flash` when not at its price peak.
    Flash,
    /// MiniMax-M3.
    M3,
    /// Codex `gpt-6-sol`. Requires an operator gate before dispatch.
    Codex,
}

impl Rung {
    /// Every rung, in ladder order.
    pub const LADDER: [Rung; 4] = [Rung::Local, Rung::Flash, Rung::M3, Rung::Codex];

    /// The next rung up, or `None` at the top.
    pub fn next(self) -> Option<Rung> {
        match self {
            Rung::Local => Some(Rung::Flash),
            Rung::Flash => Some(Rung::M3),
            Rung::M3 => Some(Rung::Codex),
            Rung::Codex => None,
        }
    }

    /// The panel this rung dispatches. `deepseek_peak` drops `deepseek-flash`,
    /// which is the whole reason the price window is an input: at peak, the
    /// Flash rung runs MiniMax alone instead of paying for a DeepSeek call.
    pub fn panel(self, deepseek_peak: bool) -> Vec<&'static str> {
        match self {
            Rung::Local => vec!["qwen38", "gemma4-31b"],
            Rung::Flash => {
                if deepseek_peak {
                    vec!["MiniMax-M3.1-Flash-Preview"]
                } else {
                    vec!["MiniMax-M3.1-Flash-Preview", "deepseek-flash"]
                }
            }
            Rung::M3 => vec!["MiniMax-M3"],
            Rung::Codex => vec![CODEX_MODEL],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Rung::Local => "local",
            Rung::Flash => "flash",
            Rung::M3 => "m3",
            Rung::Codex => "codex",
        }
    }
}

impl fmt::Display for Rung {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Rung {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Ok(Rung::Local),
            "flash" | "m3.1-flash" => Ok(Rung::Flash),
            "m3" | "minimax-m3" => Ok(Rung::M3),
            "codex" | "gpt-6-sol" => Ok(Rung::Codex),
            other => Err(format!("unknown rung '{other}'")),
        }
    }
}

/// The model family a reviewer belongs to. Families, not models, are what the
/// two-family approval rule counts: two MiniMax models are one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ModelFamily {
    #[serde(rename = "nvidia/nemotron")]
    NvidiaNemotron,
    #[serde(rename = "google/gemma")]
    GoogleGemma,
    #[serde(rename = "minimax")]
    Minimax,
    #[serde(rename = "deepseek")]
    Deepseek,
    #[serde(rename = "openai/codex")]
    OpenAiCodex,
    #[serde(rename = "qwen")]
    Qwen,
}

impl ModelFamily {
    /// The family a model id belongs to, or `None` when the id is not one the
    /// policy knows. Used when a recorded reviewer result omits its family, so
    /// a history cannot claim a second family by naming an unknown model.
    pub fn of_model(model: &str) -> Option<Self> {
        let model = model.to_ascii_lowercase();
        if model.contains("nemotron") || model.starts_with("nvidia/") {
            Some(Self::NvidiaNemotron)
        } else if model.contains("gemma") || model.starts_with("google/") {
            Some(Self::GoogleGemma)
        } else if model.contains("deepseek") {
            Some(Self::Deepseek)
        } else if model.contains("codex") || model.contains(CODEX_MODEL) {
            Some(Self::OpenAiCodex)
        } else if model.contains("qwen") {
            Some(Self::Qwen)
        } else if model.contains("minimax") {
            // Checked last: `MiniMax-M3.1-Flash` also contains no other family's
            // marker, but a future `deepseek-minimax` id must not land here by
            // accident of substring order.
            Some(Self::Minimax)
        } else {
            None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::NvidiaNemotron => "nvidia/nemotron",
            Self::GoogleGemma => "google/gemma",
            Self::Minimax => "minimax",
            Self::Deepseek => "deepseek",
            Self::OpenAiCodex => "openai/codex",
            Self::Qwen => "qwen",
        }
    }
}

impl fmt::Display for ModelFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What one reviewer returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    /// A structured approve. Only this verdict can ever contribute to approval.
    Approve,
    /// Changes requested; the round raised findings.
    RequestChanges,
    /// Opinion with no blocking claim.
    Comment,
    /// The reviewer did not answer. Never an approval.
    Failed,
}

/// What happened to one finding, recorded by whoever verified it against the
/// source rather than by the reviewer that raised it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingDisposition {
    /// Still true and still unfixed: it blocks.
    Open,
    /// Real, and since fixed.
    Fixed,
    /// Checked against the source and wrong: the code was right.
    Disproved,
    /// Acknowledged, deliberately not fixed now. Does not count as resolved for
    /// the non-convergence rule (the round still left an unaccounted claim).
    Deferred,
}

/// One reviewer finding, with its verified disposition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFinding {
    /// `critical` / `high` / `medium` / `low` / `info` (case-insensitive).
    pub severity: String,
    /// Short title. Two rounds raising the same title are the same finding for
    /// the "new finding" rule.
    pub title: String,
    pub disposition: FindingDisposition,
}

impl ReviewFinding {
    pub fn is_blocking(&self) -> bool {
        BLOCKING_SEVERITIES.contains(&self.severity.trim().to_ascii_lowercase().as_str())
    }

    /// Resolved for the non-convergence rule: disproved or fixed.
    pub fn is_resolved(&self) -> bool {
        matches!(
            self.disposition,
            FindingDisposition::Fixed | FindingDisposition::Disproved
        )
    }

    /// The identity used by the "new finding" rule: severity-insensitive title,
    /// case-folded and whitespace-collapsed.
    pub fn identity(&self) -> String {
        self.title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    }
}

/// One reviewer's structured result in a round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerResult {
    /// The model id that answered (`(failed)` for a reviewer that did not).
    pub model: String,
    /// The model family. When absent it is derived from `model` by
    /// [`ModelFamily::of_model`], and an unknown model contributes no family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<ModelFamily>,
    pub verdict: ReviewVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
}

impl ReviewerResult {
    /// The family this result counts toward the two-family rule.
    pub fn resolved_family(&self) -> Option<ModelFamily> {
        self.family.or_else(|| ModelFamily::of_model(&self.model))
    }

    pub fn failed(&self) -> bool {
        self.verdict == ReviewVerdict::Failed
    }
}

/// One review round: the panel that was dispatched and what came back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRound {
    /// The rung in force when this round was dispatched. The decision reads the
    /// ladder position from the history instead of taking it as a separate
    /// input, so the history alone determines the decision.
    pub rung: Rung,
    /// How many reviewers the panel dispatched. A round that returns fewer
    /// results than this is partial and can never approve.
    pub requested: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// The round's own record that its output was cut off.
    pub truncated: bool,
    #[serde(default)]
    pub reviewers: Vec<ReviewerResult>,
}

impl ReviewRound {
    /// Rule 1: a round that is empty, truncated, short of its panel, or carries
    /// any failed reviewer is not usable evidence for an approval.
    pub fn is_complete(&self) -> bool {
        !self.truncated
            && !self.reviewers.is_empty()
            && self.requested > 0
            && self.reviewers.len() >= self.requested
            && !self.reviewers.iter().any(ReviewerResult::failed)
    }

    /// Every finding raised in this round.
    pub fn findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.reviewers.iter().flat_map(|r| r.findings.iter())
    }

    /// The families that returned a structured approve in this round.
    pub fn approving_families(&self) -> BTreeSet<ModelFamily> {
        self.reviewers
            .iter()
            .filter(|reviewer| reviewer.verdict == ReviewVerdict::Approve)
            .filter_map(ReviewerResult::resolved_family)
            .collect()
    }

    /// Whether any blocking finding in this round is still open.
    pub fn has_open_blocking(&self) -> bool {
        self.findings()
            .any(|finding| finding.is_blocking() && finding.disposition == FindingDisposition::Open)
    }

    /// Whether every blocking finding in this round was disproved or fixed.
    pub fn blocking_all_resolved(&self) -> bool {
        self.findings()
            .filter(|finding| finding.is_blocking())
            .all(ReviewFinding::is_resolved)
    }

    /// Whether this round raised a blocking finding no earlier round raised.
    pub fn raises_new_blocking(&self, earlier: &[ReviewRound]) -> bool {
        let seen: BTreeSet<String> = earlier
            .iter()
            .flat_map(ReviewRound::findings)
            .map(ReviewFinding::identity)
            .collect();
        self.findings()
            .filter(|finding| finding.is_blocking())
            .any(|finding| !seen.contains(&finding.identity()))
    }
}

/// The whole review history the decision reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewHistory {
    /// Rounds in dispatch order.
    #[serde(default)]
    pub rounds: Vec<ReviewRound>,
    /// Whether DeepSeek is at its price peak, which drops `deepseek-flash` from
    /// the Flash rung's panel. Default false (off-peak) when the caller does not
    /// say, so the cheaper-by-default path is never the accidental one.
    #[serde(default)]
    pub deepseek_peak: bool,
}

/// The decision, in the four shapes the SOP routes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    /// The run may proceed as approved.
    Approve,
    /// Run one more round on the same rung with this panel.
    NextRound { rung: Rung, panel: Vec<String> },
    /// Advance one rung.
    Escalate {
        rung: Rung,
        /// True exactly when the target rung is Codex, which must clear an
        /// operator gate before it dispatches. Carried as a field rather than
        /// left to the SOP to infer from `rung`, so the gate is a condition the
        /// engine evaluates (`$.steps.N.requires_gate == "true"`) rather than
        /// routing prose an authoring surface could reorder into the wrong path.
        requires_gate: bool,
    },
    /// Stop and ask a human; the ladder cannot advance further on its own.
    AskOperator { reason: String },
}

/// Why the last round cannot be an approval, for logs and the operator prompt.
fn unusable_reason(round: &ReviewRound) -> Option<&'static str> {
    if round.truncated {
        return Some("the round was truncated");
    }
    if round.reviewers.is_empty() {
        return Some("the round returned no reviewer results");
    }
    if round.requested == 0 {
        return Some("the round records no dispatched panel size");
    }
    if round.reviewers.len() < round.requested {
        return Some("the round is partial (fewer results than the panel dispatched)");
    }
    if round.reviewers.iter().any(ReviewerResult::failed) {
        return Some("a reviewer failed");
    }
    None
}

/// How many times the current rung has returned an unusable round.
fn rung_failures(rounds: &[ReviewRound], rung: Rung) -> usize {
    rounds
        .iter()
        .filter(|round| round.rung == rung)
        .filter(|round| unusable_reason(round).is_some())
        .count()
}

/// Rule 4's three-round window: the last three COMPLETE rounds each raised a
/// blocking finding no earlier round raised, and every blocking finding of each
/// of the two preceding rounds was disproved or fixed. The reviews are moving
/// and nothing is converging, so the panel is the problem, not the code.
///
/// Only complete rounds count as evidence. Rule 1 already holds that a failed,
/// truncated or partial round is not usable evidence for an approval; it is not
/// usable evidence of movement either, so a half-answered round cannot push a run
/// up the ladder.
///
/// The newest round is deliberately NOT required to be resolved: it raised the
/// new claims this escalation is reacting to, and at the moment the decision
/// runs they are still open.
pub fn non_converged(rounds: &[ReviewRound]) -> bool {
    let complete: Vec<usize> = rounds
        .iter()
        .enumerate()
        .filter(|(_, round)| round.is_complete())
        .map(|(index, _)| index)
        .collect();
    // The three most recent complete rounds, as indices into `rounds`. Taken with
    // `get` rather than arithmetic so every index is bounds-checked against the
    // vector, not against an assumed length: a window that cannot be formed is
    // simply not non-convergence.
    let window = complete.len().checked_sub(3);
    let [first_at, second_at, third_at] = match window.and_then(|start| {
        Some([
            complete.get(start)?,
            complete.get(start + 1)?,
            complete.get(start + 2)?,
        ])
    }) {
        Some(window) => window,
        None => return false,
    };
    let first = &rounds[*first_at];
    let second = &rounds[*second_at];
    let third = &rounds[*third_at];
    first.raises_new_blocking(&rounds[..*first_at])
        && second.raises_new_blocking(&rounds[..*second_at])
        && third.raises_new_blocking(&rounds[..*third_at])
        && first.blocking_all_resolved()
        && second.blocking_all_resolved()
}

/// Rule 2: the approval test for one complete round.
fn approves(round: &ReviewRound) -> bool {
    if round.has_open_blocking() {
        return false;
    }
    let families = round.approving_families();
    if families.len() >= 2 {
        return true;
    }
    // One Codex approve counts only when Codex was reached by escalation, which
    // is exactly the case in which the SOP passed an operator gate to get there.
    families.contains(&ModelFamily::OpenAiCodex) && round.rung == Rung::Codex
}

/// Escalate one rung, or stop at the top of the ladder with the reason.
fn escalate(current: Rung, cause: &str) -> Decision {
    match current.next() {
        Some(rung) => Decision::Escalate {
            requires_gate: rung == Rung::Codex,
            rung,
        },
        None => Decision::AskOperator {
            reason: format!(
                "top of the escalation ladder ({current}) reached: {cause}; the policy cannot \
                 escalate further on its own"
            ),
        },
    }
}

/// The decision function. Pure: no clock, no I/O, no model.
pub fn decide(history: &ReviewHistory) -> Decision {
    let Some(last) = history.rounds.last() else {
        return Decision::AskOperator {
            reason: "no review round has completed; there is nothing to decide".to_string(),
        };
    };
    let current = last.rung;

    // Rule 1 first: an unusable round can never be an approval, so it can only
    // ask for another attempt or for a better panel.
    if let Some(reason) = unusable_reason(last) {
        if rung_failures(&history.rounds, current) >= 2 {
            return escalate(current, reason);
        }
        return Decision::NextRound {
            rung: current,
            panel: current
                .panel(history.deepseek_peak)
                .into_iter()
                .map(str::to_string)
                .collect(),
        };
    }

    // Rule 2 before rule 4: two families approving is a hard stop, even in a
    // history that has been escalating.
    if approves(last) {
        return Decision::Approve;
    }

    if rung_failures(&history.rounds, current) >= 2 {
        return escalate(
            current,
            "the rung returned two failed or unparseable rounds",
        );
    }
    if non_converged(&history.rounds) {
        return escalate(
            current,
            "three consecutive rounds raised new blocking findings while the previous rounds' \
             blocking findings were all disproved or fixed",
        );
    }

    // Any other complete round that did not approve: run the same rung again.
    // `NextRound` never carries the Codex panel — reaching Codex is an
    // `Escalate`, which the SOP gates on an operator approval.
    match current {
        Rung::Codex => Decision::AskOperator {
            reason: format!(
                "the {current} rung returned a complete round that is not an approval, and the \
                 ladder cannot escalate past codex without a human"
            ),
        },
        rung => Decision::NextRound {
            rung,
            panel: rung
                .panel(history.deepseek_peak)
                .into_iter()
                .map(str::to_string)
                .collect(),
        },
    }
}

/// `review.decide` capability. A pure function exposed as a step: it has no
/// adapter, so unlike `forge.comment` / `hive.*` it is never fail-closed — there
/// is nothing to inject. What it does have is a schema, so a malformed history
/// is a step failure the SOP routes, not a silent "escalate anyway".
pub struct ReviewDecideCapability;

impl ReviewDecideCapability {
    pub const ID: &'static str = "review.decide";
}

impl SopCapability for ReviewDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic review-escalation decision over the recorded review history",
            deterministic: true,
            idempotent: true,
            reversible: true,
            supports_retry: true,
            required_permissions: Vec::new(),
            input_schema: Some(json!({
                "type": "object",
                "required": ["rounds"],
                "properties": {
                    "rounds": { "type": "array", "description": "review rounds so far, in dispatch order" },
                    "deepseek_peak": { "type": "boolean", "description": "drop deepseek-flash from the flash panel when true" },
                    "input": { "description": "the piped run payload carrying the accumulated review history" }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision"],
                "properties": {
                    "decision": { "type": "string", "description": "approve | next_round | escalate | ask_operator" },
                    "rung": { "type": "string", "description": "the rung the decision acts on" },
                    "requires_gate": { "type": "boolean", "description": "an escalate decision reaching codex must clear an operator gate first" },
                    "panel": { "type": "array", "items": { "type": "string" }, "description": "panel for a next_round decision" },
                    "reason": { "type": "string", "description": "why a decision needs an operator" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let history = match resolve_history(&input) {
            Ok(history) => history,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        Ok(CapabilityResult::success(
            serde_json::to_value(decide(&history)).map_err(anyhow::Error::msg)?,
        ))
    }
}

/// Read the history from the step input: the piped run payload first, then the
/// authored plane (so a step can also be exercised with a literal `with` block).
fn resolve_history(input: &Value) -> std::result::Result<ReviewHistory, String> {
    let piped = input.get("input").filter(|value| value.is_object());
    let source = match (input.get("rounds"), piped.and_then(|p| p.get("rounds"))) {
        (Some(_), Some(_)) => {
            return Err(
                "review.decide: 'rounds' is set both in the step's `with` and in the run \
                        payload; the decision must read exactly one history"
                    .to_string(),
            );
        }
        (Some(rounds), None) => rounds,
        (None, Some(rounds)) => rounds,
        (None, None) => {
            return Err(
                "review.decide: missing 'rounds' — pipe the accumulated review history or set it \
                 in the step's `with`"
                    .to_string(),
            );
        }
    };
    let mut history: ReviewHistory = serde_json::from_value(json!({ "rounds": source }))
        .map_err(|error| format!("review.decide: review history is malformed: {error}"))?;
    // `deepseek_peak` is a fact about the moment the decision runs, not about the
    // rounds, so it is never read out of the recorded history.
    let peak = piped
        .and_then(|piped| piped.get("deepseek_peak"))
        .or_else(|| input.get("deepseek_peak"));
    match peak {
        None | Some(Value::Null) => history.deepseek_peak = false,
        Some(Value::Bool(flag)) => history.deepseek_peak = *flag,
        Some(_) => {
            return Err("review.decide: 'deepseek_peak' must be a boolean".to_string());
        }
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(severity: &str, title: &str, disposition: FindingDisposition) -> ReviewFinding {
        ReviewFinding {
            severity: severity.to_string(),
            title: title.to_string(),
            disposition,
        }
    }

    fn reviewer(
        model: &str,
        verdict: ReviewVerdict,
        findings: Vec<ReviewFinding>,
    ) -> ReviewerResult {
        ReviewerResult {
            model: model.to_string(),
            family: None,
            verdict,
            findings,
        }
    }

    fn round(rung: Rung, reviewers: Vec<ReviewerResult>) -> ReviewRound {
        ReviewRound {
            rung,
            requested: reviewers.len(),
            truncated: false,
            reviewers,
        }
    }

    fn history(rounds: Vec<ReviewRound>) -> ReviewHistory {
        ReviewHistory {
            rounds,
            deepseek_peak: false,
        }
    }

    // ── ladder ────────────────────────────────────────────────────

    #[test]
    fn ladder_is_ordered_and_ends_at_codex() {
        assert_eq!(Rung::Local.next(), Some(Rung::Flash));
        assert_eq!(Rung::Flash.next(), Some(Rung::M3));
        assert_eq!(Rung::M3.next(), Some(Rung::Codex));
        assert_eq!(Rung::Codex.next(), None);
        assert!(Rung::Local < Rung::Codex);
    }

    #[test]
    fn flash_panel_drops_deepseek_at_its_price_peak() {
        assert_eq!(
            Rung::Flash.panel(false),
            vec!["MiniMax-M3.1-Flash-Preview", "deepseek-flash"]
        );
        assert_eq!(Rung::Flash.panel(true), vec!["MiniMax-M3.1-Flash-Preview"]);
    }

    #[test]
    fn models_map_to_the_policy_families() {
        assert_eq!(
            ModelFamily::of_model("nvidia/nemotron-3-ultra-550b-a55b"),
            Some(ModelFamily::NvidiaNemotron)
        );
        assert_eq!(
            ModelFamily::of_model("gemma4-31b"),
            Some(ModelFamily::GoogleGemma)
        );
        assert_eq!(
            ModelFamily::of_model("MiniMax-M3.1-Flash-Preview"),
            Some(ModelFamily::Minimax)
        );
        assert_eq!(
            ModelFamily::of_model("deepseek-flash"),
            Some(ModelFamily::Deepseek)
        );
        assert_eq!(
            ModelFamily::of_model(CODEX_MODEL),
            Some(ModelFamily::OpenAiCodex)
        );
        assert_eq!(ModelFamily::of_model("qwen38"), Some(ModelFamily::Qwen));
        assert_eq!(ModelFamily::of_model("some-unknown-model"), None);
    }

    // ── rule 1: a failed / partial / empty round is never approval ──

    #[test]
    fn an_empty_history_asks_the_operator() {
        assert!(matches!(
            decide(&history(vec![])),
            Decision::AskOperator { .. }
        ));
    }

    #[test]
    fn a_failed_reviewer_is_never_an_approval() {
        let decision = decide(&history(vec![round(
            Rung::Local,
            vec![
                reviewer("gemma4-31b", ReviewVerdict::Approve, vec![]),
                reviewer("(failed)", ReviewVerdict::Failed, vec![]),
            ],
        )]));
        assert!(
            !matches!(decision, Decision::Approve),
            "a round with a failed reviewer must not approve: {decision:?}"
        );
        assert!(matches!(decision, Decision::NextRound { .. }));
    }

    #[test]
    fn a_partial_round_is_never_an_approval() {
        let mut partial = round(
            Rung::Local,
            vec![reviewer("gemma4-31b", ReviewVerdict::Approve, vec![])],
        );
        partial.requested = 2;
        let decision = decide(&history(vec![partial]));
        assert!(matches!(
            decision,
            Decision::NextRound {
                rung: Rung::Local,
                ..
            }
        ));
    }

    #[test]
    fn a_truncated_round_is_never_an_approval() {
        let mut truncated = round(
            Rung::Local,
            vec![
                reviewer("gemma4-31b", ReviewVerdict::Approve, vec![]),
                reviewer("qwen38", ReviewVerdict::Approve, vec![]),
            ],
        );
        truncated.truncated = true;
        let decision = decide(&history(vec![truncated]));
        assert!(matches!(decision, Decision::NextRound { .. }));
    }

    #[test]
    fn a_round_that_approves_with_an_open_blocking_finding_does_not_approve() {
        let decision = decide(&history(vec![round(
            Rung::Local,
            vec![
                reviewer(
                    "gemma4-31b",
                    ReviewVerdict::Approve,
                    vec![finding(
                        "critical",
                        "guard drops the row",
                        FindingDisposition::Open,
                    )],
                ),
                reviewer("qwen38", ReviewVerdict::Approve, vec![]),
            ],
        )]));
        assert!(matches!(decision, Decision::NextRound { .. }));
    }

    // ── rule 2: two families, or one codex approve after escalation ──

    #[test]
    fn two_families_approving_the_same_round_approve() {
        let decision = decide(&history(vec![round(
            Rung::Local,
            vec![
                reviewer("gemma4-31b", ReviewVerdict::Approve, vec![]),
                reviewer("deepseek-flash", ReviewVerdict::Approve, vec![]),
            ],
        )]));
        assert_eq!(decision, Decision::Approve);
    }

    #[test]
    fn two_models_of_one_family_are_not_two_families() {
        let decision = decide(&history(vec![round(
            Rung::M3,
            vec![
                reviewer("MiniMax-M3", ReviewVerdict::Approve, vec![]),
                reviewer("MiniMax-M3.1-Flash-Preview", ReviewVerdict::Approve, vec![]),
            ],
        )]));
        assert!(
            matches!(decision, Decision::NextRound { rung: Rung::M3, .. }),
            "both approvals are minimax; got {decision:?}"
        );
    }

    #[test]
    fn one_family_approving_does_not_approve() {
        let decision = decide(&history(vec![round(
            Rung::Local,
            vec![reviewer("gemma4-31b", ReviewVerdict::Approve, vec![])],
        )]));
        assert!(matches!(decision, Decision::NextRound { .. }));
    }

    #[test]
    fn a_codex_approve_counts_only_after_escalation_reached_codex() {
        let approved = decide(&history(vec![round(
            Rung::Codex,
            vec![reviewer(CODEX_MODEL, ReviewVerdict::Approve, vec![])],
        )]));
        assert_eq!(approved, Decision::Approve);

        let not_escalated = decide(&history(vec![round(
            Rung::M3,
            vec![reviewer(CODEX_MODEL, ReviewVerdict::Approve, vec![])],
        )]));
        assert!(
            !matches!(not_escalated, Decision::Approve),
            "a codex approve on a rung that never escalated to codex must not approve"
        );
    }

    #[test]
    fn an_approve_from_an_earlier_round_does_not_carry_forward() {
        let decision = decide(&history(vec![
            round(
                Rung::Local,
                vec![
                    reviewer("gemma4-31b", ReviewVerdict::Approve, vec![]),
                    reviewer("deepseek-flash", ReviewVerdict::Approve, vec![]),
                ],
            ),
            round(
                Rung::Local,
                vec![reviewer(
                    "qwen38",
                    ReviewVerdict::RequestChanges,
                    vec![finding("high", "new claim", FindingDisposition::Open)],
                )],
            ),
        ]));
        assert!(
            !matches!(decision, Decision::Approve),
            "the latest round is the evidence; got {decision:?}"
        );
    }

    // ── rule 3: codex is reached by escalation, never by NextRound ──

    #[test]
    fn next_round_never_carries_the_codex_panel() {
        let rounds: Vec<ReviewRound> = (0..6)
            .map(|index| {
                round(
                    Rung::Codex,
                    vec![reviewer(
                        "qwen38",
                        ReviewVerdict::RequestChanges,
                        vec![finding(
                            "high",
                            &format!("claim {index}"),
                            FindingDisposition::Open,
                        )],
                    )],
                )
            })
            .collect();
        for prefix in 1..=rounds.len() {
            let decision = decide(&history(rounds[..prefix].to_vec()));
            if let Decision::NextRound { panel, .. } = &decision {
                assert!(
                    !panel.iter().any(|model| model == CODEX_MODEL),
                    "a next_round decision must never dispatch codex directly: {decision:?}"
                );
            }
        }
    }

    #[test]
    fn a_non_converged_history_escalates_one_rung() {
        let mut rounds = Vec::new();
        for index in 0..3 {
            rounds.push(round(
                Rung::Flash,
                vec![reviewer(
                    "gemma4-31b",
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        &format!("claim {index}"),
                        FindingDisposition::Disproved,
                    )],
                )],
            ));
        }
        assert!(non_converged(&rounds));
        assert_eq!(
            decide(&history(rounds)),
            Decision::Escalate {
                rung: Rung::M3,
                requires_gate: false
            }
        );
    }

    #[test]
    fn a_deferred_blocking_finding_does_not_count_as_resolved() {
        let mut rounds = Vec::new();
        for index in 0..3 {
            rounds.push(round(
                Rung::Flash,
                vec![reviewer(
                    "gemma4-31b",
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        &format!("claim {index}"),
                        FindingDisposition::Deferred,
                    )],
                )],
            ));
        }
        assert!(
            !non_converged(&rounds),
            "the policy escalates on new blocking findings whose predecessors were \
             DISPROVED OR FIXED. A deferred claim is neither, so the window never \
             closes and the run stays on its rung: an acknowledged open claim is \
             work to do, not evidence that this panel cannot converge."
        );
        // The same history with those claims resolved IS non-convergence, which
        // is what proves the disposition is the only thing being tested.
        let resolved: Vec<ReviewRound> = rounds
            .iter()
            .map(|round| ReviewRound {
                reviewers: vec![reviewer(
                    "gemma4-31b",
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        &round.reviewers[0].findings[0].title,
                        FindingDisposition::Disproved,
                    )],
                )],
                ..round.clone()
            })
            .collect();
        assert!(non_converged(&resolved));
    }

    /// The window is formed from the three most recent COMPLETE rounds, so the
    /// boundary case (exactly three) must be handled without indexing past the
    /// end and must actually reach the rule.
    #[test]
    fn non_convergence_holds_at_exactly_three_complete_rounds() {
        let rounds: Vec<ReviewRound> = (0..3)
            .map(|index| {
                round(
                    Rung::Flash,
                    vec![reviewer(
                        "gemma4-31b",
                        ReviewVerdict::RequestChanges,
                        vec![finding(
                            "critical",
                            &format!("claim {index}"),
                            FindingDisposition::Disproved,
                        )],
                    )],
                )
            })
            .collect();
        assert_eq!(rounds.len(), 3);
        assert!(!non_converged(&rounds[..2]), "two rounds is not a window");
        assert!(
            non_converged(&rounds),
            "three complete rounds is the window"
        );
        assert_eq!(
            decide(&history(rounds)),
            Decision::Escalate {
                rung: Rung::M3,
                requires_gate: false
            }
        );
    }

    #[test]
    fn a_repeated_claim_is_not_a_new_finding() {
        let mut rounds = Vec::new();
        for _ in 0..3 {
            rounds.push(round(
                Rung::Flash,
                vec![reviewer(
                    "gemma4-31b",
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        "same claim",
                        FindingDisposition::Disproved,
                    )],
                )],
            ));
        }
        assert!(
            !non_converged(&rounds),
            "the panel is repeating itself, not moving"
        );
    }

    #[test]
    fn an_unresolved_claim_two_rounds_back_blocks_non_convergence() {
        let mut rounds = Vec::new();
        // Round 0 leaves a critical claim open; rounds 1 and 2 raise new ones.
        rounds.push(round(
            Rung::Flash,
            vec![reviewer(
                "gemma4-31b",
                ReviewVerdict::RequestChanges,
                vec![finding(
                    "critical",
                    "old open claim",
                    FindingDisposition::Open,
                )],
            )],
        ));
        for index in 1..3 {
            rounds.push(round(
                Rung::Flash,
                vec![reviewer(
                    "gemma4-31b",
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        &format!("claim {index}"),
                        FindingDisposition::Disproved,
                    )],
                )],
            ));
        }
        assert!(
            !non_converged(&rounds),
            "an unaccounted claim from three rounds ago means the run is not converging on nothing"
        );
    }

    #[test]
    fn two_failed_rounds_on_a_rung_escalate() {
        let mut first = round(
            Rung::Flash,
            vec![reviewer(
                "gemma4-31b",
                ReviewVerdict::RequestChanges,
                vec![],
            )],
        );
        first.requested = 2; // partial: the second reviewer never answered
        let second = round(
            Rung::Flash,
            vec![reviewer("(failed)", ReviewVerdict::Failed, vec![])],
        );
        assert_eq!(
            decide(&history(vec![
                round(
                    Rung::Local,
                    vec![reviewer(
                        "gemma4-31b",
                        ReviewVerdict::RequestChanges,
                        vec![finding("high", "local claim", FindingDisposition::Fixed)],
                    )],
                ),
                first,
                second,
            ])),
            Decision::Escalate {
                rung: Rung::M3,
                requires_gate: false
            }
        );
    }

    #[test]
    fn the_top_of_the_ladder_asks_the_operator() {
        let mut rounds = Vec::new();
        for index in 0..3 {
            rounds.push(round(
                Rung::Codex,
                vec![reviewer(
                    CODEX_MODEL,
                    ReviewVerdict::RequestChanges,
                    vec![finding(
                        "critical",
                        &format!("codex claim {index}"),
                        FindingDisposition::Disproved,
                    )],
                )],
            ));
        }
        let decision = decide(&history(rounds));
        assert!(
            matches!(decision, Decision::AskOperator { .. }),
            "the ladder must not loop; got {decision:?}"
        );
    }

    #[test]
    fn a_non_approving_codex_round_asks_the_operator() {
        let decision = decide(&history(vec![round(
            Rung::Codex,
            vec![reviewer(
                CODEX_MODEL,
                ReviewVerdict::RequestChanges,
                vec![finding("high", "sandbox gate", FindingDisposition::Fixed)],
            )],
        )]));
        assert!(
            matches!(decision, Decision::AskOperator { .. }),
            "a non-approving codex round has nowhere left to escalate: got {decision:?}"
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
    fn capability_decides_from_a_piped_history() {
        let input = json!({
            "input": {
                "rounds": [{
                    "rung": "local",
                    "requested": 2,
                    "reviewers": [
                        {"model": "gemma4-31b", "verdict": "approve"},
                        {"model": "deepseek-flash", "verdict": "approve"}
                    ]
                }]
            }
        });
        let out = ReviewDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["decision"], "approve");
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_history() {
        let out = ReviewDecideCapability
            .execute(ctx(), json!({"input": {"rounds": [{"rung": "nonsense"}]}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));

        let out = ReviewDecideCapability.execute(ctx(), json!({})).unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("missing 'rounds'"));

        let out = ReviewDecideCapability
            .execute(
                ctx(),
                json!({"rounds": [], "input": {"rounds": [], "deepseek_peak": "yes"}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("exactly one history"));
    }

    #[test]
    fn capability_honours_deepseek_peak_on_the_emitted_panel() {
        let input = json!({
            "input": {
                "deepseek_peak": true,
                "rounds": [{
                    "rung": "flash",
                    "requested": 1,
                    "reviewers": [{"model": "gemma4-31b", "verdict": "request_changes"}]
                }]
            }
        });
        let out = ReviewDecideCapability.execute(ctx(), input).unwrap();
        assert_eq!(out.output["decision"], "next_round");
        assert_eq!(out.output["rung"], "flash");
        assert_eq!(out.output["panel"], json!(["MiniMax-M3.1-Flash-Preview"]));
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        let registry_input = json!({
            "input": {
                "rounds": [{
                    "rung": "codex",
                    "requested": 1,
                    "reviewers": [{"model": CODEX_MODEL, "verdict": "approve"}]
                }]
            }
        });
        let out = ReviewDecideCapability
            .execute(ctx(), registry_input)
            .unwrap();
        let schema = ReviewDecideCapability.describe().output_schema.unwrap();
        crate::sop::schema::validate_value(&schema, &out.output)
            .expect("the capability's own output must satisfy its declared schema");
    }
}
