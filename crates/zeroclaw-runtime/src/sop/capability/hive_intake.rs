//! `hive_intake.decide` — the deterministic decision for whether a job request
//! becomes a Hive job.
//!
//! Job intake is a gate, not work: the decision is whether the request is
//! well-formed enough to dispatch, and the dispatch itself is
//! `hive.job_create` (the adapter from phase 1). Nothing here talks to the bus.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! 1. **Required clauses.** The brief must state, and the checker must find,
//!    every clause in [`REQUIRED_CLAUSES`]: work only in the job workspace or a
//!    new `~/Projects` dir; push only to GIT-HOST; no GitHub/GitLab/PR actions;
//!    never `git add -A`; never `git stash`; structured zoder APPROVE; author
//!    Jason Perlow with no AI attribution. A missing clause is `repair`, naming
//!    exactly which ones — never a silent accept.
//! 2. **`build` jobs need `eligible_kinds = ["zeroclaw"]`.** A build job
//!    without it is `repair`: it is a missing clause in the request, not a
//!    rejected project.
//! 3. **RiskyEats jobs are never eligible on HOST-C and never run the
//!    pipeline/publish.** Either is `reject` — the request as written cannot
//!    become a job.
//! 4. **DeepSeek-preferring jobs are deferred during the UTC peak windows**
//!    (01:00–04:00 and 06:00–10:00, Mon–Fri), where DeepSeek doubles its price.
//!    A peak-window request is `defer {until}`; the same request off-peak is
//!    accepted.
//! 5. **A missing `base_branch` is rejected unless the job `depends_on` the job
//!    that creates it.** A job may legitimately build a branch that does not
//!    exist yet, but only when it names its creator.
//! 6. **Weekly paid spend above 70% of $200 escalates to the operator.** That
//!    is `ask_operator`, not a silent accept and not a hard reject: the work is
//!    legitimate, the budget is the problem.
//!
//! ## Determinism
//!
//! No clock, no I/O, no model. "Now" arrives as an explicit `now` field on the
//! request (see [`UtcNow`]), so the peak-window test is a table lookup and not a
//! `SystemTime::now()` a test cannot control.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// The weekly paid-spend budget for the fleet.
pub const WEEKLY_PAID_BUDGET_USD: f64 = 200.0;

/// The fraction of the weekly budget above which a job escalates to the
/// operator.
pub const SPEND_ESCALATION_FRACTION: f64 = 0.70;

/// The spend above which intake escalates: `200 * 0.70 = 140`.
pub const SPEND_ESCALATION_USD: f64 = WEEKLY_PAID_BUDGET_USD * SPEND_ESCALATION_FRACTION;

/// The host the pipeline must never run a RiskyEats job on.
pub const RISKYEATS_FORBIDDEN_HOST: &str = "HOST-C";

/// The `eligible_kinds` a `build` job must carry.
pub const REQUIRED_BUILD_ELIGIBLE_KIND: &str = "zeroclaw";

/// Every clause the brief must contain. The order here is the order a `repair`
/// lists them in, so the operator sees the same list every time.
pub const REQUIRED_CLAUSES: &[&str] = &[
    "work only in the job workspace or a new ~/Projects dir",
    "push only to GIT-HOST",
    "no GitHub/GitLab/PR actions",
    "never git add -A",
    "never git stash",
    "structured zoder APPROVE",
    "author Jason Perlow with no AI attribution",
];

/// The two workspace-hygiene clauses, named as a slice OF [`REQUIRED_CLAUSES`]
/// rather than as a second copy of the strings: a duplicate literal is a
/// constant that can drift from the list the decision actually enforces.
pub const GIT_SAFETY_CLAUSES: &[&str] = &[REQUIRED_CLAUSES[3], REQUIRED_CLAUSES[4]];

/// A UTC instant, supplied by the caller so the decision stays pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UtcNow {
    /// 0 = Sunday .. 6 = Saturday (the civil convention; the policy windows are
    /// Mon–Fri).
    pub weekday: u8,
    /// Hour of day, 0..=23.
    pub hour: u8,
}

/// The two DeepSeek peak windows, as `(start_hour, end_hour_exclusive)`.
pub const PEAK_WINDOWS: &[(u8, u8)] = &[(1, 4), (6, 10)];

impl UtcNow {
    /// Whether DeepSeek is at its price peak right now. Both halves matter: the
    /// windows are Mon–Fri only, so a Saturday 02:00 dispatch is off-peak.
    pub fn is_deepseek_peak(self) -> bool {
        let weekday = self.weekday;
        if !(1..=5).contains(&weekday) {
            return false;
        }
        PEAK_WINDOWS
            .iter()
            .any(|(start, end)| self.hour >= *start && self.hour < *end)
    }

    /// The next hour at which the peak ends, used as the `defer {until}` value.
    /// Off-peak callers never reach this; the peak function above guarantees it.
    pub fn next_off_peak_hour(self) -> u8 {
        PEAK_WINDOWS
            .iter()
            .find(|(start, end)| self.hour >= *start && self.hour < *end)
            .map(|(_, end)| *end)
            .unwrap_or(self.hour)
    }

    fn label(self) -> String {
        let day = match self.weekday {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            _ => "Saturday",
        };
        format!("{day} {:02}:00Z", self.hour)
    }
}

/// The clauses a checker found in the brief. One bool per clause: the checker is
/// a deterministic scan, and it records which clause it matched, not a score.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseFindings {
    #[serde(default)]
    pub workspace_only: bool,
    #[serde(default)]
    pub argonas_push_only: bool,
    #[serde(default)]
    pub no_forge_pr_actions: bool,
    #[serde(default)]
    pub no_git_add_all: bool,
    #[serde(default)]
    pub no_git_stash: bool,
    #[serde(default)]
    pub zoder_approve: bool,
    #[serde(default)]
    pub author_no_attribution: bool,
}

impl ClauseFindings {
    /// Which of [`REQUIRED_CLAUSES`] are missing, in the policy's order.
    pub fn missing(&self) -> Vec<String> {
        let present = [
            (self.workspace_only, REQUIRED_CLAUSES[0]),
            (self.argonas_push_only, REQUIRED_CLAUSES[1]),
            (self.no_forge_pr_actions, REQUIRED_CLAUSES[2]),
            (self.no_git_add_all, REQUIRED_CLAUSES[3]),
            (self.no_git_stash, REQUIRED_CLAUSES[4]),
            (self.zoder_approve, REQUIRED_CLAUSES[5]),
            (self.author_no_attribution, REQUIRED_CLAUSES[6]),
        ];
        present
            .into_iter()
            .filter(|(found, _)| !found)
            .map(|(_, clause)| (*clause).to_string())
            .collect()
    }

    pub fn all_present(&self) -> bool {
        self.missing().is_empty()
    }

    /// A findings record with every clause present. Tests mutate one field at a
    /// time from here.
    pub fn all() -> Self {
        ClauseFindings {
            workspace_only: true,
            argonas_push_only: true,
            no_forge_pr_actions: true,
            no_git_add_all: true,
            no_git_stash: true,
            zoder_approve: true,
            author_no_attribution: true,
        }
    }
}

/// The recorded job request the decision reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRequest {
    /// Who is asking, as a URN. Carried through to `hive.job_create`, which
    /// also sends it as the `X-Hive-Actor` header.
    #[serde(default)]
    pub submitter_urn: String,
    /// The bus job kind (`build`, `code-edit`, `review`, ...).
    #[serde(default)]
    pub kind: String,
    /// The project tag. `RiskyEats` triggers rule 3.
    #[serde(default)]
    pub project: String,
    /// The branch the worker checks out.
    #[serde(default)]
    pub head_branch: String,
    /// The upstream base branch, when the job names one.
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Whether the base branch already exists on the forge. A `None` base
    /// branch is not a missing one.
    #[serde(default)]
    pub base_branch_exists: bool,
    /// Whether the job names a `depends_on` job that creates the base branch.
    #[serde(default)]
    pub depends_on_base_branch_creator: bool,
    #[serde(default)]
    pub eligible_kinds: Option<Vec<String>>,
    #[serde(default)]
    pub eligible_hosts: Option<Vec<String>>,
    /// Ranked model preference; a DeepSeek model in here triggers the deferral.
    #[serde(default)]
    pub preferred_models: Option<Vec<String>>,
    /// What the brief says. Kept so the recorded decision can name it.
    #[serde(default)]
    pub brief: String,
    /// The job description handed to the bus on dispatch.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub clauses: ClauseFindings,
    /// Weekly paid spend so far, in USD.
    #[serde(default)]
    pub weekly_paid_usd: f64,
    /// Whether the request prefers a DeepSeek model.
    #[serde(default)]
    pub prefers_deepseek: bool,
}

impl JobRequest {
    /// Rule 3: a RiskyEats job. Case-insensitive, because the project tag is
    /// written by humans.
    pub fn is_riskyeats(&self) -> bool {
        self.project.trim().eq_ignore_ascii_case("RiskyEats")
    }

    /// Whether the job is restricted away from HOST-C by rule 3.
    pub fn is_eligible_on_argos(&self) -> bool {
        self.eligible_hosts.as_deref().is_some_and(|hosts| {
            hosts
                .iter()
                .any(|host| host.trim().eq_ignore_ascii_case(RISKYEATS_FORBIDDEN_HOST))
        })
    }

    /// Rule 2: a `build` job must carry exactly the zeroclaw eligible kind.
    pub fn build_kind_missing(&self) -> bool {
        self.kind.trim().eq_ignore_ascii_case("build")
            && !self.eligible_kinds.as_deref().is_some_and(|kinds| {
                kinds
                    .iter()
                    .any(|k| k.trim() == REQUIRED_BUILD_ELIGIBLE_KIND)
            })
    }
}

/// The decision, in the four shapes the SOP routes on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum IntakeDecision {
    /// Dispatch it: the next step is `hive.job_create`.
    ///
    /// The accepted request is echoed whole under `job` so the record says what
    /// was judged, AND its three per-job fields are lifted to the top level.
    /// That lift is not decoration: it is what makes the next step work against
    /// the real adapter. `hive.job_create` reads `submitter_urn`,
    /// `head_branch` and `description` from the run payload and REFUSES a
    /// payload carrying a routing field (`kind`, `project`, `repo`,
    /// `base_branch`, `eligible_kinds`, `eligible_hosts`, `preferred_models`),
    /// because those are the authored plane. An `accept` that nested everything
    /// under `job` would therefore dispatch a job with no head branch; an
    /// `accept` that spread the whole request would be refused outright.
    Accept {
        /// Boxed so the enum stays small enough to move by value: the job is a
        /// dozen `String`s, and an `accept` that made every other variant pay
        /// for that size would be paying for a decision this SOP almost never
        /// makes.
        job: Box<JobRequest>,
        head_branch: String,
        submitter_urn: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// The brief is missing clauses; they are named so the request can be fixed.
    Repair { missing_clauses: Vec<String> },
    /// Not now; try at the end of the peak window.
    Defer {
        /// When the window closes, in UTC.
        until: String,
        /// When the request arrived, in UTC, so the record shows how long the
        /// job waited and which window it hit.
        at: String,
    },
    /// This request cannot become a job as written.
    Reject { reason: String },
    /// The work is fine; the budget is not. The operator decides.
    AskOperator { reason: String },
}

impl IntakeDecision {
    /// The port name the SOP's switch routes on. Kept next to the enum so a
    /// variant cannot be added without its route being considered.
    pub fn port(&self) -> &'static str {
        match self {
            IntakeDecision::Accept { .. } => "accept",
            IntakeDecision::Repair { .. } => "repair",
            IntakeDecision::Defer { .. } => "defer",
            IntakeDecision::Reject { .. } => "reject",
            IntakeDecision::AskOperator { .. } => "ask_operator",
        }
    }
}

/// The decision function. Pure: `now` is an input, so there is no clock to
/// stub and no test that can disagree with the policy.
pub fn decide(request: &JobRequest, now: UtcNow) -> IntakeDecision {
    // Rule 1 first: a request that is missing clauses cannot be evaluated
    // honestly, and repairing it is cheaper than rejecting it.
    let missing = request.clauses.missing();
    if !missing.is_empty() {
        return IntakeDecision::Repair {
            missing_clauses: missing,
        };
    }

    // Rule 2: a build job without its eligible kind is a missing clause too, so
    // it is repaired rather than rejected.
    if request.build_kind_missing() {
        return IntakeDecision::Repair {
            missing_clauses: vec![format!(
                "build jobs must set eligible_kinds=[\"{REQUIRED_BUILD_ELIGIBLE_KIND}\"]"
            )],
        };
    }

    // Rule 3: both halves are rejections. A RiskyEats job on HOST-C, or a
    // RiskyEats job that runs the pipeline/publish, cannot be repaired into
    // something that is allowed.
    if request.is_riskyeats() {
        if request.is_eligible_on_argos() {
            return IntakeDecision::Reject {
                reason: format!(
                    "RiskyEats jobs are never eligible on {RISKYEATS_FORBIDDEN_HOST}; this job names \
                     it in eligible_hosts"
                ),
            };
        }
        return IntakeDecision::Reject {
            reason: "RiskyEats jobs never run the pipeline/publish from intake; submit it as a \
                     data task instead"
                .to_string(),
        };
    }

    // Rule 4: defer rather than reject. The job is fine; the price is not.
    if request.prefers_deepseek && now.is_deepseek_peak() {
        return IntakeDecision::Defer {
            until: format!(
                "{:02}:00Z, when the DeepSeek peak window ends",
                now.next_off_peak_hour()
            ),
            at: now.label(),
        };
    }

    // Rule 5: a missing base branch is legitimate only when the job names the
    // job that creates it.
    if request.base_branch.is_some()
        && !request.base_branch_exists
        && !request.depends_on_base_branch_creator
    {
        return IntakeDecision::Reject {
            reason: format!(
                "base_branch {:?} does not exist and the job does not depends_on the job that \
                 creates it",
                request.base_branch.clone().unwrap_or_default()
            ),
        };
    }

    // Rule 6: the budget gate escalates; it never rejects the work and never
    // accepts it silently.
    if request.weekly_paid_usd > SPEND_ESCALATION_USD {
        return IntakeDecision::AskOperator {
            reason: format!(
                "weekly paid spend is ${:.2}, above {:.0}% of the ${:.0} weekly budget",
                request.weekly_paid_usd,
                SPEND_ESCALATION_FRACTION * 100.0,
                WEEKLY_PAID_BUDGET_USD
            ),
        };
    }

    // The three per-job fields are read off the SAME clone that goes into the
    // box, not off the borrowed request: one clone of the request, not one plus
    // three more.
    let job = Box::new(request.clone());
    IntakeDecision::Accept {
        head_branch: job.head_branch.clone(),
        submitter_urn: job.submitter_urn.clone(),
        description: job.description.clone(),
        job,
    }
}

/// `hive_intake.decide` capability. A pure function exposed as a step, with the
/// same shape as `review.decide`: a schema, so a malformed request is a step
/// failure the SOP routes rather than a job dispatched on a guess.
pub struct HiveIntakeDecideCapability;

impl HiveIntakeDecideCapability {
    pub const ID: &'static str = "hive_intake.decide";
}

impl SopCapability for HiveIntakeDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic Hive job-intake decision over the recorded job request",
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
                        "required": ["job"],
                        "description": "the intake payload WRAPS the job: `now` is a second field beside it",
                        "properties": {
                            "job": { "description": "the recorded job request" },
                            "now": { "description": "{weekday, hour} in UTC, so the peak-window test is pure" }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision"],
                "properties": {
                    "decision": { "type": "string", "description": "accept | repair | defer | reject | ask_operator" },
                    "job": { "description": "the accepted job, echoed back for the record" },
                    "head_branch": { "type": "string", "description": "lifted for hive.job_create, which reads it from the payload" },
                    "submitter_urn": { "type": "string", "description": "lifted for hive.job_create" },
                    "description": { "type": "string", "description": "lifted for hive.job_create" },
                    "missing_clauses": { "type": "array", "items": { "type": "string" }, "description": "what the brief must add" },
                    "until": { "type": "string", "description": "when the peak window closes, in UTC" },
                    "at": { "type": "string", "description": "when the request arrived, in UTC" },
                    "reason": { "type": "string", "description": "why it was rejected or escalated" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let (job, now) = match resolve_intake(&input) {
            Ok(pair) => pair,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        Ok(CapabilityResult::success(
            serde_json::to_value(decide(&job, now)).map_err(anyhow::Error::msg)?,
        ))
    }
}

/// Read `job` and `now` from the piped payload or the authored plane, exactly
/// one source.
fn resolve_intake(input: &Value) -> std::result::Result<(JobRequest, UtcNow), String> {
    // The intake payload WRAPS its subject: `{"job": ..., "now": ...}`, because
    // `now` is a second field beside the job and not part of it.
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "hive_intake.decide",
            "job request",
            "pipe {job, now} or set it in the step's `with`",
        )
    })?;
    let job: JobRequest = source
        .get("job")
        .cloned()
        .ok_or_else(|| "hive_intake.decide: missing 'job' in the payload".to_string())
        .and_then(|value| {
            serde_json::from_value(value)
                .map_err(|error| format!("hive_intake.decide: job request is malformed: {error}"))
        })?;
    let now: UtcNow = match source.get("now") {
        None | Some(Value::Null) => UtcNow {
            weekday: 1,
            hour: 12,
        },
        Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
            format!("hive_intake.decide: 'now' must be {{weekday, hour}} in UTC: {error}")
        })?,
    };
    if now.weekday > 6 || now.hour > 23 {
        return Err(format!(
            "hive_intake.decide: 'now' is out of range (weekday {}, hour {})",
            now.weekday, now.hour
        ));
    }
    Ok((job, now))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> JobRequest {
        JobRequest {
            submitter_urn: "urn:zeroclaw:agent:default".to_string(),
            kind: "code-edit".to_string(),
            project: "zeroclaw".to_string(),
            head_branch: "feat/sop-decision-set-20261022".to_string(),
            base_branch: Some("master".to_string()),
            base_branch_exists: true,
            depends_on_base_branch_creator: false,
            eligible_kinds: None,
            eligible_hosts: None,
            preferred_models: None,
            brief: "Work in the job workspace. Push only to GIT-HOST. Never git stash.".to_string(),
            description: Some("implement the four decision SOPs".to_string()),
            clauses: ClauseFindings::all(),
            weekly_paid_usd: 0.0,
            prefers_deepseek: false,
        }
    }

    fn off_peak() -> UtcNow {
        UtcNow {
            weekday: 3,
            hour: 12,
        }
    }

    #[test]
    fn a_complete_request_off_peak_under_budget_is_accepted() {
        assert!(matches!(
            decide(&request(), off_peak()),
            IntakeDecision::Accept { .. }
        ));
    }

    /// Rule 1, every clause, both directions.
    /// A clause name paired with the mutation that drops it.
    type ClauseMutator = (&'static str, fn(&mut ClauseFindings));

    #[test]
    fn every_required_clause_is_required() {
        assert_eq!(ClauseFindings::all().missing(), Vec::<String>::new());
        let mutators: Vec<ClauseMutator> = vec![
            (
                "work only in the job workspace or a new ~/Projects dir",
                |c| c.workspace_only = false,
            ),
            ("push only to GIT-HOST", |c| c.argonas_push_only = false),
            ("no GitHub/GitLab/PR actions", |c| {
                c.no_forge_pr_actions = false
            }),
            ("never git add -A", |c| c.no_git_add_all = false),
            ("never git stash", |c| c.no_git_stash = false),
            ("structured zoder APPROVE", |c| c.zoder_approve = false),
            ("author Jason Perlow with no AI attribution", |c| {
                c.author_no_attribution = false
            }),
        ];
        assert_eq!(mutators.len(), REQUIRED_CLAUSES.len());
        for (clause, drop) in mutators {
            let mut findings = ClauseFindings::all();
            drop(&mut findings);
            let mut req = request();
            req.clauses = findings;
            let IntakeDecision::Repair { missing_clauses } = decide(&req, off_peak()) else {
                panic!(
                    "dropping '{clause}' must repair, got {:?}",
                    decide(&req, off_peak())
                );
            };
            assert_eq!(
                missing_clauses,
                vec![clause.to_string()],
                "the repair must name exactly the dropped clause"
            );
            // And with it restored, the same request accepts: both directions.
            let mut ok = request();
            ok.clauses = ClauseFindings::all();
            assert!(matches!(
                decide(&ok, off_peak()),
                IntakeDecision::Accept { .. }
            ));
        }
    }

    /// A repair lists every missing clause at once, in policy order.
    #[test]
    fn a_repair_names_every_missing_clause_in_policy_order() {
        let mut req = request();
        req.clauses = ClauseFindings::default();
        let IntakeDecision::Repair { missing_clauses } = decide(&req, off_peak()) else {
            panic!("an empty brief must repair");
        };
        assert_eq!(
            missing_clauses,
            REQUIRED_CLAUSES
                .iter()
                .map(|c| (*c).to_string())
                .collect::<Vec<_>>()
        );
    }

    /// The two git-safety clauses are named as such.
    #[test]
    fn the_git_safety_clauses_are_workspace_hygiene_not_optional() {
        let mut findings = ClauseFindings::all();
        findings.no_git_add_all = false;
        findings.no_git_stash = false;
        assert_eq!(
            findings.missing(),
            GIT_SAFETY_CLAUSES
                .iter()
                .map(|c| (*c).to_string())
                .collect::<Vec<_>>()
        );
    }

    /// Rule 2, both directions, and only for `build`.
    #[test]
    fn a_build_job_must_carry_the_zeroclaw_eligible_kind() {
        let mut build = request();
        build.kind = "build".to_string();
        build.eligible_kinds = None;
        let decision = decide(&build, off_peak());
        let IntakeDecision::Repair { missing_clauses } = &decision else {
            panic!("a build job without eligible_kinds must repair, got {decision:?}");
        };
        assert!(
            missing_clauses[0].contains("zeroclaw"),
            "the repair must name the required kind: {missing_clauses:?}"
        );

        build.eligible_kinds = Some(vec![REQUIRED_BUILD_ELIGIBLE_KIND.to_string()]);
        assert!(matches!(
            decide(&build, off_peak()),
            IntakeDecision::Accept { .. }
        ));

        // A non-build job is unaffected by rule 2.
        let mut review = request();
        review.kind = "review".to_string();
        assert!(matches!(
            decide(&review, off_peak()),
            IntakeDecision::Accept { .. }
        ));
    }

    /// Rule 3, both halves, both directions.
    #[test]
    fn riskyeats_jobs_are_never_eligible_on_argos_and_never_run_the_pipeline() {
        let mut riskyeats = request();
        riskyeats.project = "RiskyEats".to_string();
        let IntakeDecision::Reject { reason } = decide(&riskyeats, off_peak()) else {
            panic!(
                "a RiskyEats job must be rejected, got {:?}",
                decide(&riskyeats, off_peak())
            );
        };
        assert!(
            reason.contains("pipeline"),
            "the rejection must name the pipeline: {reason}"
        );

        riskyeats.eligible_hosts = Some(vec![RISKYEATS_FORBIDDEN_HOST.to_string()]);
        let IntakeDecision::Reject { reason } = decide(&riskyeats, off_peak()) else {
            panic!("a RiskyEats job on HOST-C must be rejected");
        };
        assert!(
            reason.contains("HOST-C"),
            "the rejection must name HOST-C: {reason}"
        );

        // Off HOST-C and not RiskyEats, the same host is fine.
        let mut other = request();
        other.eligible_hosts = Some(vec![RISKYEATS_FORBIDDEN_HOST.to_string()]);
        assert!(matches!(
            decide(&other, off_peak()),
            IntakeDecision::Accept { .. }
        ));
    }

    /// The project tag is matched case-insensitively, because humans write it.
    #[test]
    fn the_riskyeats_project_tag_is_case_insensitive() {
        let mut req = request();
        req.project = "riskyeats".to_string();
        assert!(matches!(
            decide(&req, off_peak()),
            IntakeDecision::Reject { .. }
        ));
    }

    /// Rule 4, both windows, both directions, and the Mon–Fri limit.
    #[test]
    fn deepseek_jobs_defer_during_the_peak_windows_only() {
        let mut deepseek = request();
        deepseek.prefers_deepseek = true;

        for hour in PEAK_WINDOWS.iter().flat_map(|(s, e)| *s..*e) {
            let decision = decide(&deepseek, UtcNow { weekday: 1, hour });
            let IntakeDecision::Defer { until, at } = decision else {
                panic!("hour {hour} is inside a peak window, got {decision:?}");
            };
            let now = UtcNow { weekday: 1, hour };
            assert!(
                until.contains(&format!("{:02}:00Z", now.next_off_peak_hour())),
                "the deferral must say when the window closes: {until}"
            );
            assert_eq!(at, now.label(), "the record must show when it arrived");
        }

        for hour in [0u8, 4, 5, 10, 23] {
            let decision = decide(&deepseek, UtcNow { weekday: 1, hour });
            assert!(
                matches!(decision, IntakeDecision::Accept { .. }),
                "hour {hour} is off-peak, got {decision:?}"
            );
        }

        // Weekends are off-peak even inside a window.
        for weekday in [0u8, 6] {
            let decision = decide(&deepseek, UtcNow { weekday, hour: 2 });
            assert!(
                matches!(decision, IntakeDecision::Accept { .. }),
                "weekday {weekday} hour 2 is off-peak, got {decision:?}"
            );
        }
    }

    /// The deferral is about the request's model preference, not the calendar
    /// alone: a non-DeepSeek job in the peak is not deferred.
    #[test]
    fn only_deepseek_preferring_jobs_are_deferred() {
        let peak = UtcNow {
            weekday: 2,
            hour: 7,
        };
        assert!(matches!(
            decide(&request(), peak),
            IntakeDecision::Accept { .. }
        ));
    }

    /// Rule 5, both directions.
    #[test]
    fn a_missing_base_branch_needs_its_creator() {
        let mut req = request();
        req.base_branch = Some("feat/does-not-exist".to_string());
        req.base_branch_exists = false;
        req.depends_on_base_branch_creator = false;
        let IntakeDecision::Reject { reason } = decide(&req, off_peak()) else {
            panic!("a nonexistent base branch must be rejected without a creator");
        };
        assert!(
            reason.contains("feat/does-not-exist"),
            "the rejection must name the branch: {reason}"
        );

        req.depends_on_base_branch_creator = true;
        assert!(matches!(
            decide(&req, off_peak()),
            IntakeDecision::Accept { .. }
        ));

        // A branch that exists needs neither.
        let mut existing = request();
        existing.base_branch_exists = true;
        existing.depends_on_base_branch_creator = false;
        assert!(matches!(
            decide(&existing, off_peak()),
            IntakeDecision::Accept { .. }
        ));

        // No base branch at all is not a missing one.
        let mut none = request();
        none.base_branch = None;
        none.base_branch_exists = false;
        assert!(matches!(
            decide(&none, off_peak()),
            IntakeDecision::Accept { .. }
        ));
    }

    /// Rule 6, both directions, on the exact boundary.
    #[test]
    fn spend_above_seventy_percent_escalates_and_the_boundary_does_not() {
        let mut at_budget = request();
        at_budget.weekly_paid_usd = SPEND_ESCALATION_USD;
        assert!(
            matches!(
                decide(&at_budget, off_peak()),
                IntakeDecision::Accept { .. }
            ),
            "exactly 70% of $200 is within the rule"
        );

        at_budget.weekly_paid_usd = SPEND_ESCALATION_USD + 0.01;
        let decision = decide(&at_budget, off_peak());
        assert!(
            matches!(decision, IntakeDecision::AskOperator { .. }),
            "above 70% escalates, got {decision:?}"
        );
        let IntakeDecision::AskOperator { reason } = decision else {
            unreachable!()
        };
        assert!(
            reason.contains("weekly"),
            "the escalation must name the weekly budget: {reason}"
        );
        assert_eq!(SPEND_ESCALATION_USD, 140.0);
    }

    /// Every port has a name, so the SOP's switch is total.
    #[test]
    fn every_decision_has_a_routing_port() {
        let accepted = decide(&request(), off_peak());
        assert_eq!(accepted.port(), "accept");
        assert_eq!(
            IntakeDecision::Repair {
                missing_clauses: vec![]
            }
            .port(),
            "repair"
        );
        assert_eq!(
            IntakeDecision::Defer {
                until: "04:00Z".to_string(),
                at: "Monday 02:00Z".to_string(),
            }
            .port(),
            "defer"
        );
        assert_eq!(
            IntakeDecision::Reject {
                reason: "r".to_string()
            }
            .port(),
            "reject"
        );
        assert_eq!(
            IntakeDecision::AskOperator {
                reason: "r".to_string()
            }
            .port(),
            "ask_operator"
        );
    }

    /// The accepted job is echoed back whole, so the next step has exactly what
    /// was judged.
    #[test]
    fn the_accepted_job_is_echoed_back_whole() {
        let mut req = request();
        req.eligible_kinds = Some(vec![REQUIRED_BUILD_ELIGIBLE_KIND.to_string()]);
        let IntakeDecision::Accept { job, .. } = decide(&req, off_peak()) else {
            panic!("expected accept");
        };
        assert_eq!(*job, req);
    }

    /// The `accept` output is directly dispatchable: it carries the three fields
    /// `hive.job_create` reads from the run payload, and it carries NO routing
    /// field, which that adapter refuses. This is the coupling between the two
    /// capabilities, pinned rather than assumed.
    #[test]
    fn an_accept_is_directly_dispatchable_and_carries_no_routing_field() {
        let req = request();
        let output = serde_json::to_value(decide(&req, off_peak())).unwrap();

        // The payload the dispatch step's `hive.job_create` will receive is the
        // decision output itself.
        assert_eq!(output["decision"], "accept");
        assert_eq!(
            output["head_branch"], req.head_branch,
            "hive.job_create reads head_branch from the payload"
        );
        assert_eq!(
            output["submitter_urn"], req.submitter_urn,
            "hive.job_create reads submitter_urn from the payload"
        );
        assert_eq!(output["description"], "implement the four decision SOPs");
        assert_eq!(output["job"]["kind"], "code-edit");

        // Routing fields stay authored. `ROUTING_FIELDS` is the adapter's own
        // list; duplicating it here would be the drift this assertion exists to
        // prevent, so assert against the names the adapter documents.
        for field in [
            "kind",
            "project",
            "repo",
            "base_branch",
            "eligible_kinds",
            "eligible_hosts",
            "preferred_models",
        ] {
            assert!(
                output.get(field).is_none(),
                "an accept must not put routing field '{field}' in the payload: the adapter \
                 refuses it"
            );
        }
    }

    // ── the peak table, spelled out ──────────────────────────────

    #[test]
    fn the_peak_window_table_is_the_policy_table() {
        assert_eq!(PEAK_WINDOWS, &[(1, 4), (6, 10)]);
        // Boundaries: 01:00 and 03:59 are in, 04:00 and 00:59 are out.
        assert!(
            UtcNow {
                weekday: 1,
                hour: 1
            }
            .is_deepseek_peak()
        );
        assert!(
            UtcNow {
                weekday: 1,
                hour: 3
            }
            .is_deepseek_peak()
        );
        assert!(
            !UtcNow {
                weekday: 1,
                hour: 4
            }
            .is_deepseek_peak()
        );
        assert!(
            !UtcNow {
                weekday: 1,
                hour: 0
            }
            .is_deepseek_peak()
        );
        assert!(
            UtcNow {
                weekday: 1,
                hour: 6
            }
            .is_deepseek_peak()
        );
        assert!(
            UtcNow {
                weekday: 1,
                hour: 9
            }
            .is_deepseek_peak()
        );
        assert!(
            !UtcNow {
                weekday: 1,
                hour: 10
            }
            .is_deepseek_peak()
        );
        // Friday is in; Saturday and Sunday are out.
        assert!(
            UtcNow {
                weekday: 5,
                hour: 2
            }
            .is_deepseek_peak()
        );
        assert!(
            !UtcNow {
                weekday: 6,
                hour: 2
            }
            .is_deepseek_peak()
        );
        assert!(
            !UtcNow {
                weekday: 0,
                hour: 2
            }
            .is_deepseek_peak()
        );
        assert!(
            UtcNow {
                weekday: 3,
                hour: 2
            }
            .label()
            .starts_with("Wednesday")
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
                "job": {
                    "kind": "code-edit",
                    "project": "zeroclaw",
                    "base_branch": "master",
                    "base_branch_exists": true,
                    "clauses": ClauseFindings::all()
                },
                "now": {"weekday": 3, "hour": 12}
            }
        });
        let out = HiveIntakeDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["decision"], "accept");
    }

    #[test]
    fn capability_defaults_now_to_off_peak_when_absent() {
        let input = json!({
            "input": {
                "job": {"kind": "code-edit", "clauses": ClauseFindings::all()},
            }
        });
        let out = HiveIntakeDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.output["decision"], "accept");
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_request() {
        let out = HiveIntakeDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no job request"));

        let out = HiveIntakeDecideCapability
            .execute(ctx(), json!({"job": {"kind": 7}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));

        let out = HiveIntakeDecideCapability
            .execute(
                ctx(),
                json!({"job": {"clauses": ClauseFindings::all()}, "input": {"job": {}}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(
            out.error.unwrap().contains("exactly one"),
            "an authored plane and a payload together are refused, not merged"
        );

        let out = HiveIntakeDecideCapability
            .execute(
                ctx(),
                json!({"job": {"clauses": ClauseFindings::all()}, "now": {"weekday": 9, "hour": 1}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("out of range"));
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        for decision in [
            IntakeDecision::Accept {
                job: Box::new(
                    serde_json::from_value(json!({
                        "kind": "code-edit",
                        "project": "zeroclaw",
                        "clauses": ClauseFindings::all()
                    }))
                    .unwrap(),
                ),
                head_branch: "b".to_string(),
                submitter_urn: "u".to_string(),
                description: None,
            },
            IntakeDecision::Repair {
                missing_clauses: vec!["never git stash".to_string()],
            },
            IntakeDecision::Defer {
                until: "04:00Z".to_string(),
                at: "Monday 02:00Z".to_string(),
            },
            IntakeDecision::Reject {
                reason: "r".to_string(),
            },
            IntakeDecision::AskOperator {
                reason: "r".to_string(),
            },
        ] {
            let output = serde_json::to_value(&decision).unwrap();
            let schema = HiveIntakeDecideCapability.describe().output_schema.unwrap();
            crate::sop::schema::validate_value(&schema, &output)
                .expect("every decision shape must satisfy the declared schema");
        }
    }
}
