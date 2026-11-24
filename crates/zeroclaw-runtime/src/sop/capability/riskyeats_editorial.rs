//! `riskyeats_editorial.decide` — the deterministic decision for what a
//! candidate RiskyEats item may say when it is published.
//!
//! ## Scope: this SOP decides and records; it does not replace the pipeline
//!
//! The pipeline's code-level guards (the ones that stop a bad row reaching the
//! database) **stay exactly where they are**. This SOP is the layer above them:
//! it reads the evidence a candidate item was built from, decides whether the
//! item may be published as worded, and records the decision through
//! `mnemos.store`. It never writes production data and never bypasses a guard —
//! a production-data change or a ledger supersession it clears still needs the
//! operator's `approval` step, and the pipeline runs unchanged behind it.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! 1. **A lone uncorroborated news article never confirms a closure.** A
//!    closure whose only evidence is one non-official signal is demoted, not
//!    published as a closure.
//! 2. **The article-wide fail-safe.** An emergency-order / inspection roundup
//!    that says a venue reopened never yields a permanent closure for *any*
//!    venue in that article, unless that venue has **its own adjacent
//!    permanence claim**. The exemption is per-venue and must be adjacent in the
//!    evidence: a claim about a different venue, or one separated by another
//!    row, does not lift the block.
//! 3. **Share cards** name at most **25 venues over 30 days**, **worst
//!    severity first**, with **metro + county in the header** and **each
//!    venue's town**.
//! 4. **Any production-data change or ledger supersession requires operator
//!    approval.** Without it the item is `ask_operator`, never published.
//!
//! ## Determinism
//!
//! No clock, no I/O, no model. The evidence rows are the recorded facts.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// A share card may name at most this many venues.
pub const SHARE_CARD_MAX_VENUES: usize = 25;

/// …over at most this many days.
pub const SHARE_CARD_MAX_DAYS: u32 = 30;

/// What kind of candidate item this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Closure,
    Opening,
    NearMissShareCard,
    Alert,
}

impl ItemKind {
    pub const ALL: [ItemKind; 4] = [
        ItemKind::Closure,
        ItemKind::Opening,
        ItemKind::NearMissShareCard,
        ItemKind::Alert,
    ];

    fn label(self) -> &'static str {
        match self {
            ItemKind::Closure => "closure",
            ItemKind::Opening => "opening",
            ItemKind::NearMissShareCard => "near_miss_share_card",
            ItemKind::Alert => "alert",
        }
    }
}

impl std::fmt::Display for ItemKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// How serious a venue is for a share card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueSeverity {
    Low,
    Medium,
    High,
    Critical,
}

impl VenueSeverity {
    fn label(self) -> &'static str {
        match self {
            VenueSeverity::Low => "low",
            VenueSeverity::Medium => "medium",
            VenueSeverity::High => "high",
            VenueSeverity::Critical => "critical",
        }
    }
}

impl std::fmt::Display for VenueSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One evidence row behind the candidate item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRow {
    /// Which venue the row is about. Rule 2's exemption is keyed on this, and a
    /// row about a different venue never lifts the block.
    pub venue: String,
    /// The signal class. `official` covers inspection and emergency-order
    /// records; everything else is corroboration at best and, alone, nothing.
    #[serde(default)]
    pub official: bool,
    /// Whether this row is a news article. A lone news article is the exact
    /// single-signal case rule 1 demotes.
    #[serde(default)]
    pub news_article: bool,
    /// Whether this row is a permanence claim (as opposed to a reopening claim).
    #[serde(default)]
    pub permanence_claim: bool,
    /// Whether this row says the venue **reopened**, i.e. it is the counter-
    /// evidence rule 2 is about.
    #[serde(default)]
    pub reopened: bool,
    /// The row's position in the source article. Rule 2's exemption requires
    /// the claim to be **adjacent** to the row about that venue.
    #[serde(default)]
    pub index: usize,
}

/// The emergency-order / inspection roundup the item came from, when it came
/// from one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundupSource {
    /// Whether the roundup says a venue reopened. Rule 2 only fires on a
    /// reopening roundup; a roundup that says nothing about reopening changes
    /// nothing.
    #[serde(default)]
    pub says_reopened: bool,
    /// Every venue named anywhere in the roundup. The block is **article-wide**:
    /// being named in the same article is enough, whether or not this item is
    /// about that particular venue.
    #[serde(default)]
    pub venues: Vec<String>,
}

/// One venue named on a share card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardVenue {
    pub name: String,
    pub severity: VenueSeverity,
    /// The venue's town. Rule 3 requires one per venue.
    #[serde(default)]
    pub town: Option<String>,
}

/// A share card candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareCard {
    pub header_metro: String,
    pub header_county: String,
    #[serde(default)]
    pub venues: Vec<CardVenue>,
    /// How many days the card covers.
    #[serde(default)]
    pub window_days: u32,
}

/// The recorded candidate item the decision reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateItem {
    #[serde(default)]
    pub kind: Option<String>,
    pub venue: String,
    #[serde(default)]
    pub evidence: Vec<EvidenceRow>,
    /// The roundup this item came out of, when it came out of one.
    #[serde(default)]
    pub roundup: Option<RoundupSource>,
    /// The share card, for a `near_miss_share_card` item.
    #[serde(default)]
    pub card: Option<ShareCard>,
    /// Whether publishing this item changes production data.
    #[serde(default)]
    pub changes_production_data: bool,
    /// Whether publishing it applies a ledger supersession.
    #[serde(default)]
    pub ledger_supersession: bool,
    /// Whether an operator approved the production-data change / supersession.
    #[serde(default)]
    pub operator_approved: bool,
}

impl CandidateItem {
    pub fn item_kind(&self) -> Option<ItemKind> {
        let raw = self.kind.as_deref()?.trim().to_ascii_lowercase();
        ItemKind::ALL.into_iter().find(|kind| kind.label() == raw)
    }

    /// Rule 1: exactly one evidence row, and it is a news article. Anything
    /// else — two articles, an official record, a user report — is not the lone
    /// uncorroborated case.
    pub fn is_lone_news_article(&self) -> bool {
        self.evidence.len() == 1
            && self
                .evidence
                .first()
                .is_some_and(|row| row.news_article && !row.official)
    }

    /// Rule 2: does an emergency-order / inspection roundup that says a venue
    /// reopened name this item's venue?
    pub fn blocked_by_roundup(&self) -> bool {
        let Some(roundup) = &self.roundup else {
            return false;
        };
        if !roundup.says_reopened {
            return false;
        }
        if !roundup
            .venues
            .iter()
            .any(|venue| venue.trim().eq_ignore_ascii_case(self.venue.trim()))
        {
            return false;
        }
        // The exemption: this venue's OWN adjacent permanence claim.
        !self.has_adjacent_permanence_claim()
    }

    /// A permanence claim about **this** venue, in the row immediately before
    /// or after a row that says **this** venue reopened. A claim about another
    /// venue, or one separated from the reopening row by another row, does not
    /// count.
    ///
    /// The adjacency is anchored on the REOPENED row, because that is the row
    /// the fail-safe is about. Anchoring it on the claim instead would let two
    /// claims about different venues vouch for each other.
    pub fn has_adjacent_permanence_claim(&self) -> bool {
        self.evidence.iter().enumerate().any(|(index, row)| {
            if !row.reopened || !same_venue(row, &self.venue) {
                return false;
            }
            let adjacent = self
                .evidence
                .get(index.wrapping_sub(1))
                .into_iter()
                .chain(self.evidence.get(index + 1));
            adjacent
                .into_iter()
                .any(|neighbour| neighbour.permanence_claim && same_venue(neighbour, &self.venue))
        })
    }

    /// Rule 3, the share-card shape checks. Returns the reason to block, or
    /// `None`.
    pub fn share_card_problem(&self) -> Option<String> {
        let card = self.card.as_ref()?;
        if card.venues.len() > SHARE_CARD_MAX_VENUES {
            return Some(format!(
                "share card names {} venues, over the {SHARE_CARD_MAX_VENUES} limit",
                card.venues.len()
            ));
        }
        if card.window_days > SHARE_CARD_MAX_DAYS {
            return Some(format!(
                "share card covers {} days, over the {SHARE_CARD_MAX_DAYS}-day limit",
                card.window_days
            ));
        }
        if card.header_metro.trim().is_empty() || card.header_county.trim().is_empty() {
            return Some("share card header must carry both metro and county".to_string());
        }
        if let Some(venue) = card
            .venues
            .iter()
            .find(|v| v.town.as_deref().is_none_or(|town| town.trim().is_empty()))
        {
            return Some(format!("share card venue '{}' has no town", venue.name));
        }
        // Worst severity first: the list is sorted by descending severity, so a
        // rise anywhere is out of order.
        if let Some(index) = card
            .venues
            .windows(2)
            .position(|pair| pair[0].severity < pair[1].severity)
        {
            return Some(format!(
                "share card is not worst-severity-first: '{}' ({}) precedes '{}' ({})",
                card.venues[index].name,
                card.venues[index].severity,
                card.venues[index + 1].name,
                card.venues[index + 1].severity
            ));
        }
        None
    }
}

fn same_venue(a: &EvidenceRow, b: &str) -> bool {
    a.venue.trim().eq_ignore_ascii_case(b.trim())
}

/// The decision, in the shapes the SOP routes on.
///
/// The two routing flags are outputs, not routing prose. The condition language
/// compares scalars only — there is no "is this kind equal to X" test over an
/// enum — so the port that must catch "an approved production-data change" and
/// the port that must catch "a lone news article" both need a boolean the
/// decision itself computed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum EditorialDecision {
    /// Publish as a closure.
    PublishClosure,
    /// Publish as worded.
    Publish,
    /// Rule 1's single-signal demotion: record it, but not as a closure.
    Demote {
        reason: String,
        /// The item may still appear as this weaker kind.
        publish_as: ItemKind,
    },
    /// Blocked pending more evidence or a fix.
    Hold { reason: String },
    /// Rule 4: the operator must approve before anything is published. It
    /// carries `may_publish` so the SOP knows that clearing this gate leads to
    /// publication rather than to the summarise-only path.
    AskOperator {
        reason: String,
        /// True when an operator approval is all that stands between this item
        /// and publication.
        may_publish: bool,
    },
}

/// The decision function. Pure: no clock, no I/O, no model.
pub fn decide(item: &CandidateItem) -> EditorialDecision {
    // An item kind the table does not know is the operator's call, not a
    // default publish.
    let Some(kind) = item.item_kind() else {
        return EditorialDecision::AskOperator {
            reason: format!(
                "unrecognised candidate item kind {:?}; the editorial policy has no rules for it",
                item.kind.as_deref().unwrap_or("<none>")
            ),
            may_publish: false,
        };
    };

    // Rule 2 first: the article-wide fail-safe blocks the closure outright.
    if kind == ItemKind::Closure && item.blocked_by_roundup() {
        return EditorialDecision::Hold {
            reason: format!(
                "the emergency-order/inspection roundup that says '{}' reopened names this venue; \
                 article-wide, it cannot yield a permanent closure without this venue's own \
                 adjacent permanence claim",
                item.venue
            ),
        };
    }

    // Rule 3: the share-card shape checks, for the card item.
    if kind == ItemKind::NearMissShareCard
        && let Some(reason) = item.share_card_problem()
    {
        return EditorialDecision::Hold { reason };
    }

    // Rule 4: production-data change or ledger supersession needs the operator.
    if (item.changes_production_data || item.ledger_supersession) && !item.operator_approved {
        let what = match (item.changes_production_data, item.ledger_supersession) {
            (true, true) => "a production-data change and a ledger supersession",
            (true, false) => "a production-data change",
            (false, true) => "a ledger supersession",
            (false, false) => unreachable!("the guard requires one of the two"),
        };
        return EditorialDecision::AskOperator {
            reason: format!("{what} requires operator approval before publication"),
            // Whether clearing the gate publishes depends on the demotion rule,
            // which is evaluated next. The SOP reads this flag on the RESUMED run,
            // not on this one, so it states what the resumed run's decision will
            // say: an item that would still demote after the approval does not
            // become publishable.
            may_publish: !item.is_lone_news_article() || kind != ItemKind::Closure,
        };
    }

    // Rule 1: the lone uncorroborated news article. Demoted, never dropped:
    // the record still exists, it just does not assert a closure.
    if kind == ItemKind::Closure && item.is_lone_news_article() {
        return EditorialDecision::Demote {
            reason: "a lone uncorroborated news article never confirms a closure".to_string(),
            publish_as: ItemKind::Alert,
        };
    }

    match kind {
        ItemKind::Closure => EditorialDecision::PublishClosure,
        ItemKind::Opening | ItemKind::NearMissShareCard | ItemKind::Alert => {
            EditorialDecision::Publish
        }
    }
}

/// `riskyeats_editorial.decide` capability. A pure function exposed as a step,
/// with the same shape as `review.decide`.
pub struct RiskyEatsEditorialDecideCapability;

impl RiskyEatsEditorialDecideCapability {
    pub const ID: &'static str = "riskyeats_editorial.decide";
}

impl SopCapability for RiskyEatsEditorialDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic RiskyEats editorial decision over the recorded evidence rows",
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
                        "required": ["item"],
                        "properties": {
                            "item": { "description": "the recorded candidate item" }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision"],
                "properties": {
                    "decision": { "type": "string", "description": "publish | publish_closure | demote | hold | ask_operator" },
                    "reason": { "type": "string" },
                    "publish_as": { "type": "string", "description": "the weaker kind a demoted item may appear as" },
                    "may_publish": { "type": "boolean", "description": "an operator approval is all that stands between this item and publication" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let item = match resolve_item(&input) {
            Ok(item) => item,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        Ok(CapabilityResult::success(
            serde_json::to_value(decide(&item)).map_err(anyhow::Error::msg)?,
        ))
    }
}

fn resolve_item(input: &Value) -> std::result::Result<CandidateItem, String> {
    // The payload WRAPS its subject: `{"item": {...}}`, so the editorial record
    // and the evidence rows travel together under one key.
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "riskyeats_editorial.decide",
            "candidate item",
            "pipe the candidate item or set it in the step's `with`",
        )
    })?;
    let value = source
        .get("item")
        .cloned()
        .ok_or_else(|| "riskyeats_editorial.decide: missing 'item' in the payload".to_string())?;
    serde_json::from_value(value).map_err(|error| {
        format!("riskyeats_editorial.decide: candidate item is malformed: {error}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(venue: &str) -> EvidenceRow {
        EvidenceRow {
            venue: venue.to_string(),
            official: true,
            news_article: false,
            permanence_claim: false,
            reopened: false,
            index: 0,
        }
    }

    /// A closure with two official rows: the clean case every rule mutates away
    /// from.
    fn closure() -> CandidateItem {
        CandidateItem {
            kind: Some("closure".to_string()),
            venue: "The Diner".to_string(),
            evidence: vec![row("The Diner"), row("The Diner")],
            roundup: None,
            card: None,
            changes_production_data: false,
            ledger_supersession: false,
            operator_approved: false,
        }
    }

    fn card_venue(name: &str, severity: VenueSeverity, town: Option<&str>) -> CardVenue {
        CardVenue {
            name: name.to_string(),
            severity,
            town: town.map(str::to_string),
        }
    }

    #[test]
    fn a_corroborated_closure_publishes() {
        assert_eq!(decide(&closure()), EditorialDecision::PublishClosure);
    }

    /// Rule 1, both directions on each side of the boundary.
    #[test]
    fn a_lone_news_article_is_demoted_not_published_as_a_closure() {
        let mut lone = closure();
        lone.evidence = vec![EvidenceRow {
            news_article: true,
            official: false,
            ..row("The Diner")
        }];
        let decision = decide(&lone);
        let EditorialDecision::Demote { publish_as, reason } = &decision else {
            panic!("a lone news article must demote, got {decision:?}");
        };
        assert_eq!(*publish_as, ItemKind::Alert);
        assert!(reason.contains("lone uncorroborated"));

        // Two news articles are corroboration by the policy's own wording, which
        // demotes only the LONE case.
        let mut two = lone.clone();
        two.evidence = vec![
            EvidenceRow {
                news_article: true,
                official: false,
                ..row("The Diner")
            },
            EvidenceRow {
                news_article: true,
                official: false,
                index: 1,
                ..row("The Diner")
            },
        ];
        assert_eq!(
            decide(&two),
            EditorialDecision::PublishClosure,
            "two articles are not a lone one"
        );

        // An official record alone is not a lone news article.
        let mut official = closure();
        official.evidence = vec![row("The Diner")];
        assert_eq!(decide(&official), EditorialDecision::PublishClosure);
    }

    /// Rule 1 is scoped to closures: an alert from the same evidence publishes.
    #[test]
    fn the_demotion_rule_only_applies_to_closures() {
        let mut alert = closure();
        alert.kind = Some("alert".to_string());
        alert.evidence = vec![EvidenceRow {
            news_article: true,
            official: false,
            ..row("The Diner")
        }];
        assert_eq!(decide(&alert), EditorialDecision::Publish);
    }

    /// Rule 2, the article-wide fail-safe, both directions.
    #[test]
    fn a_reopening_roundup_blocks_a_closure_article_wide() {
        let mut item = closure();
        item.evidence = vec![row("The Diner")];
        item.roundup = Some(RoundupSource {
            says_reopened: true,
            venues: vec!["Cafe Nord".to_string(), "The Diner".to_string()],
        });
        let decision = decide(&item);
        let EditorialDecision::Hold { reason } = &decision else {
            panic!("a reopening roundup must hold, got {decision:?}");
        };
        assert!(reason.contains("article-wide"), "{reason}");

        // Article-wide: a venue named in the article is blocked even when the
        // item is about a different venue entirely.
        let mut other = item.clone();
        other.venue = "Cafe Nord".to_string();
        assert!(matches!(decide(&other), EditorialDecision::Hold { .. }));

        // A roundup that does NOT say a venue reopened changes nothing.
        let mut quiet = item.clone();
        quiet.roundup = Some(RoundupSource {
            says_reopened: false,
            venues: vec!["The Diner".to_string()],
        });
        assert_eq!(decide(&quiet), EditorialDecision::PublishClosure);

        // A roundup that does not name this venue changes nothing.
        let mut elsewhere = item;
        elsewhere.roundup = Some(RoundupSource {
            says_reopened: true,
            venues: vec!["Cafe Nord".to_string()],
        });
        assert_eq!(decide(&elsewhere), EditorialDecision::PublishClosure);
    }

    /// Rule 2's exemption: the venue's OWN adjacent permanence claim lifts it.
    #[test]
    fn only_this_venues_own_adjacent_permanence_claim_lifts_the_block() {
        // `row()` positions each entry by its vector index, so these closures
        // do not take one: adjacency is a property of the vector, not a field
        // the test sets by hand.
        let reopen = |venue: &str| EvidenceRow {
            venue: venue.to_string(),
            reopened: true,
            ..row(venue)
        };
        let claim = |venue: &str| EvidenceRow {
            venue: venue.to_string(),
            permanence_claim: true,
            ..row(venue)
        };

        let roundup = Some(RoundupSource {
            says_reopened: true,
            venues: vec!["The Diner".to_string(), "Cafe Nord".to_string()],
        });

        // Adjacent, same venue: unblocked.
        let mut adjacent = closure();
        adjacent.evidence = vec![claim("The Diner"), reopen("The Diner")];
        adjacent.roundup = roundup.clone();
        assert_eq!(
            decide(&adjacent),
            EditorialDecision::PublishClosure,
            "the venue's own adjacent permanence claim lifts the block"
        );

        // Adjacent but about ANOTHER venue: still blocked.
        let mut other_venue = adjacent.clone();
        other_venue.evidence = vec![claim("Cafe Nord"), reopen("The Diner")];
        assert!(
            matches!(decide(&other_venue), EditorialDecision::Hold { .. }),
            "another venue's adjacent claim does not lift the block"
        );

        // Same venue, but separated by another row: still blocked, because the
        // policy requires adjacency.
        let mut separated = adjacent.clone();
        separated.evidence = vec![claim("The Diner"), row("Cafe Nord"), reopen("The Diner")];
        assert!(
            matches!(decide(&separated), EditorialDecision::Hold { .. }),
            "a claim separated by another row is not adjacent"
        );
    }

    /// Rule 3, every sub-rule, both directions.
    #[test]
    fn share_cards_are_bounded_ordered_and_labelled() {
        let mut item = closure();
        item.kind = Some("near_miss_share_card".to_string());
        item.evidence = vec![row("The Diner")];

        // Exactly at the limits, worst first, fully labelled: publishes.
        item.card = Some(ShareCard {
            header_metro: "Portland".to_string(),
            header_county: "Multnomah".to_string(),
            window_days: SHARE_CARD_MAX_DAYS,
            venues: (0..SHARE_CARD_MAX_VENUES)
                .map(|index| card_venue(&format!("V{index}"), VenueSeverity::High, Some("Gresham")))
                .collect(),
        });
        assert_eq!(decide(&item), EditorialDecision::Publish);

        // One venue over the limit.
        let over_venues = &mut item.card.as_mut().unwrap().venues;
        over_venues.push(card_venue("V26", VenueSeverity::High, Some("Gresham")));
        let decision = decide(&item);
        assert!(matches!(decision, EditorialDecision::Hold { .. }));
        assert!(decision_reason(&decision).contains("over the 25 limit"));

        // One day over the limit.
        item.card.as_mut().unwrap().venues.truncate(3);
        item.card.as_mut().unwrap().window_days = SHARE_CARD_MAX_DAYS + 1;
        let decision = decide(&item);
        assert!(decision_reason(&decision).contains("over the 30-day limit"));

        // Missing header pieces.
        item.card.as_mut().unwrap().window_days = 30;
        item.card.as_mut().unwrap().header_county = "  ".to_string();
        assert!(
            decision_reason(&decide(&item)).contains("metro and county"),
            "an empty county is a missing county"
        );
        item.card.as_mut().unwrap().header_county = "Multnomah".to_string();
        item.card.as_mut().unwrap().header_metro = String::new();
        assert!(decision_reason(&decide(&item)).contains("metro and county"));

        // A venue with no town.
        item.card.as_mut().unwrap().header_metro = "Portland".to_string();
        item.card.as_mut().unwrap().venues = vec![card_venue("V0", VenueSeverity::High, None)];
        assert!(decision_reason(&decide(&item)).contains("has no town"));
    }

    /// Rule 3's ordering half, both directions.
    #[test]
    fn share_cards_are_ordered_worst_severity_first() {
        let mut item = closure();
        item.kind = Some("near_miss_share_card".to_string());
        item.evidence = vec![row("The Diner")];
        item.card = Some(ShareCard {
            header_metro: "Portland".to_string(),
            header_county: "Multnomah".to_string(),
            window_days: 30,
            venues: vec![
                card_venue("A", VenueSeverity::Critical, Some("Gresham")),
                card_venue("B", VenueSeverity::High, Some("Hillsboro")),
                card_venue("C", VenueSeverity::Low, Some("Beaverton")),
            ],
        });
        assert_eq!(decide(&item), EditorialDecision::Publish);

        // A rise anywhere in the list is out of order.
        item.card.as_mut().unwrap().venues = vec![
            card_venue("A", VenueSeverity::Low, Some("Gresham")),
            card_venue("B", VenueSeverity::Critical, Some("Hillsboro")),
        ];
        let decision = decide(&item);
        assert!(decision_reason(&decision).contains("worst-severity-first"));

        // Equal severities are fine: only a rise is a violation.
        item.card.as_mut().unwrap().venues = vec![
            card_venue("A", VenueSeverity::High, Some("Gresham")),
            card_venue("B", VenueSeverity::High, Some("Hillsboro")),
        ];
        assert_eq!(decide(&item), EditorialDecision::Publish);
    }

    /// Rule 4, both flags and both directions.
    #[test]
    fn production_data_and_ledger_supersession_need_operator_approval() {
        for (data, ledger, what) in [
            (true, false, "production-data change"),
            (false, true, "ledger supersession"),
            (
                true,
                true,
                "production-data change and a ledger supersession",
            ),
        ] {
            let mut item = closure();
            item.changes_production_data = data;
            item.ledger_supersession = ledger;
            item.operator_approved = false;
            let decision = decide(&item);
            assert!(
                matches!(decision, EditorialDecision::AskOperator { .. }),
                "{what} without approval must ask, got {decision:?}"
            );
            assert!(decision_reason(&decision).contains("operator approval"));
            let EditorialDecision::AskOperator { may_publish, .. } = &decision else {
                unreachable!()
            };
            assert!(
                *may_publish,
                "an approval is all that stands between a corroborated item and publication"
            );

            item.operator_approved = true;
            assert_eq!(
                decide(&item),
                EditorialDecision::PublishClosure,
                "{what} with approval publishes"
            );
        }
    }

    /// Rule 4 is checked before the demotion, so an approved data change is not
    /// demoted into something that would still need approval.
    #[test]
    fn the_approval_gate_precedes_the_demotion() {
        let mut item = closure();
        item.evidence = vec![EvidenceRow {
            news_article: true,
            official: false,
            ..row("The Diner")
        }];
        item.changes_production_data = true;
        assert!(matches!(
            decide(&item),
            EditorialDecision::AskOperator { .. }
        ));
    }

    /// An unknown item kind is the operator's call.
    #[test]
    fn an_unknown_kind_asks_the_operator() {
        for kind in [None, Some("".to_string()), Some("near_miss".to_string())] {
            let mut item = closure();
            item.kind = kind.clone();
            assert!(
                matches!(decide(&item), EditorialDecision::AskOperator { .. }),
                "kind {kind:?} must ask"
            );
        }
    }

    /// Every kind reaches a decision, and the four kinds are distinct.
    #[test]
    fn every_item_kind_is_decided() {
        for kind in ItemKind::ALL {
            let mut item = closure();
            item.kind = Some(kind.label().to_string());
            assert!(
                !matches!(
                    decide(&item),
                    EditorialDecision::AskOperator { reason, .. } if reason.contains("unrecognised")
                ),
                "{kind} must be a known kind"
            );
        }
        assert_eq!(ItemKind::ALL.len(), 4);
        assert_eq!(
            decide(&closure()),
            EditorialDecision::PublishClosure,
            "a closure publishes as a closure"
        );
    }

    fn decision_reason(decision: &EditorialDecision) -> &str {
        match decision {
            EditorialDecision::Hold { reason }
            | EditorialDecision::Demote { reason, .. }
            | EditorialDecision::AskOperator { reason, .. } => reason,
            EditorialDecision::Publish | EditorialDecision::PublishClosure => "",
        }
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
    fn capability_decides_from_a_piped_item() {
        let input = json!({
            "input": {
                "item": {
                    "kind": "closure",
                    "venue": "The Diner",
                    "evidence": [
                        {"venue": "The Diner", "official": true, "index": 0},
                        {"venue": "The Diner", "official": true, "index": 1}
                    ]
                }
            }
        });
        let out = RiskyEatsEditorialDecideCapability
            .execute(ctx(), input)
            .unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["decision"], "publish_closure");
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_item() {
        let out = RiskyEatsEditorialDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no candidate item"));

        let out = RiskyEatsEditorialDecideCapability
            .execute(ctx(), json!({"item": {"venue": 7}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));

        let out = RiskyEatsEditorialDecideCapability
            .execute(
                ctx(),
                json!({"item": {"venue": "a"}, "input": {"item": {"venue": "a"}}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(
            out.error.unwrap().contains("exactly one"),
            "an authored plane and a payload together are refused, not merged"
        );
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        for decision in [
            EditorialDecision::Publish,
            EditorialDecision::PublishClosure,
            EditorialDecision::Demote {
                reason: "r".to_string(),
                publish_as: ItemKind::Alert,
            },
            EditorialDecision::Hold {
                reason: "r".to_string(),
            },
            EditorialDecision::AskOperator {
                reason: "r".to_string(),
                may_publish: true,
            },
        ] {
            let output = serde_json::to_value(&decision).unwrap();
            let schema = RiskyEatsEditorialDecideCapability
                .describe()
                .output_schema
                .unwrap();
            crate::sop::schema::validate_value(&schema, &output)
                .expect("every decision shape must satisfy the declared schema");
        }
    }
}
