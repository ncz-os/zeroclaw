//! `merge_train.decide` — the deterministic decision for what merge-train may do
//! with a repository's hive branch.
//!
//! Merge-train runs unattended and touches git. Today it fast-forwards `main`
//! **and pushes the same sha to GitLab**, and opens `[DOCTOR]` merge requests
//! through the GitLab API — automation writing to a public forge, which the
//! operator's 2026-10-17 rule forbids. It also runs every 5 minutes and reports
//! a bare `run failed` when it cannot, because one missing token env var
//! (`os.environ["GLTOK"]`, read at import time) aborts the whole cycle.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! 1. **Cadence.** A cycle that arrives sooner than [`MIN_INTERVAL_SECS`] after
//!    the recorded last run is `defer`. Daily, or on a push event — not every
//!    five minutes. The last run is an input, so this is a comparison rather than
//!    a clock read.
//! 2. **A repository that failed this cycle is not pushed to.** Its recorded
//!    failure travels through to the output, so the reason is in the record
//!    rather than in a timer warning.
//! 3. **GIT_HOST is the only remote merge-train may write to directly.** A
//!    fast-forward to GIT_HOST is `fast_forward` and needs nobody's approval. Any
//!    other remote is an **outward action**: it is emitted as a request for the
//!    phase-2 `outward_send` SOP, which requires operator approval. This decision
//!    never emits "push to gitlab"; it emits "this would be outward".
//! 4. **The public-forge path is behind an explicit opt-in, off by default.**
//!    With `opt_in_outward_requests` false, a GitLab/GitHub push or merge request is
//!    `hold` — recorded, named, and not requested. Turning it on does not make
//!    merge-train push; it makes merge-train *emit the outward request*, which
//!    then meets `outward_send`'s approval gate.
//! 5. **Cherry-pick candidates are a human's job** (`hold`), as are divergent and
//!    conflicting branches: they are reported with their stats and never merged.
//! 6. **A branch with no merge base escalates.** There is nothing to compute
//!    against, so nothing to decide.
//!
//! ## Determinism
//!
//! No clock, no git, no I/O, no model. The bucket, the stats, the target remote
//! and the recorded failures are all measurements the merge-train engine has
//! already made and handed in.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// The shortest interval between two merge-train cycles. Daily, per the brief:
/// the old timer ran every 5 minutes and produced 17-21 minute runs.
pub const MIN_INTERVAL_SECS: f64 = 86_400.0;

/// The remote the merge-train may write to without an operator in the loop.
pub const CANONICAL_REMOTE: &str = "git_host";

/// The classification merge-train already computes for a branch, as a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrainBucket {
    /// Nothing to merge: the branch is already in `main`.
    Done,
    /// A pure fast-forward: `main` is an ancestor of the branch.
    FastForward,
    /// A cherry-pick candidate: behind, small, conflict-free.
    CherryPick,
    /// Too far behind, or clobbering.
    Divergent,
    /// The merge would conflict.
    Conflict,
    /// The branch shares no history with `main`.
    NoBase,
}

impl TrainBucket {
    pub const ALL: [TrainBucket; 6] = [
        TrainBucket::Done,
        TrainBucket::FastForward,
        TrainBucket::CherryPick,
        TrainBucket::Divergent,
        TrainBucket::Conflict,
        TrainBucket::NoBase,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TrainBucket::Done => "done",
            TrainBucket::FastForward => "fast_forward",
            TrainBucket::CherryPick => "cherry_pick",
            TrainBucket::Divergent => "divergent",
            TrainBucket::Conflict => "conflict",
            TrainBucket::NoBase => "no_base",
        }
    }
}

impl std::fmt::Display for TrainBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Where a write would land. Anything other than [`CANONICAL_REMOTE`] is
/// outward.
///
/// Serializes as the tagged form (`"git_host"`, or `{"public_forge":{"host":…}}`)
/// because that is what the SOP's declared output contract says.
///
/// Deserializes from EITHER that tagged form **or a plain remote string**, because
/// a remote is what the merge-train engine has: `record.target` in the input
/// contract is a string (`"git_host"`, `"gitlab.com"`,
/// `"https://oauth2:…@gitlab.com/group/proj.git"`), and deriving alone accepted the
/// literal `"git_host"` while rejecting every other remote the executor actually
/// sends — so a real payload failed to parse and the decision could never have run
/// outside the one case the unit tests happened to use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrainTarget {
    /// The operator's own canonical bare repo.
    GitHost,
    /// A public forge.
    PublicForge { host: String },
    /// Any other remote, named.
    Other { name: String },
}

impl<'de> Deserialize<'de> for TrainTarget {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // A remote STRING is what the input contract declares, so that is tried
        // first; the tagged form is what this type emits, so it is accepted too.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Shape {
            PublicForge {
                public_forge: PublicForgeBody,
            },
            Other {
                other: OtherBody,
            },
            /// The remote STRING the input contract declares.
            Remote(String),
        }
        #[derive(Deserialize)]
        struct PublicForgeBody {
            host: String,
        }
        #[derive(Deserialize)]
        struct OtherBody {
            name: String,
        }

        // Every arm is an `Ok`, so the match IS the `Result<TrainTarget, D::Error>`
        // this impl returns. There is nothing to map: the only failure is the
        // `?` above, and it has already been converted.
        match Shape::deserialize(deserializer)? {
            Shape::Remote(name) => Ok(TrainTarget::parse(&name)),
            Shape::PublicForge { public_forge } => Ok(TrainTarget::PublicForge {
                host: public_forge.host,
            }),
            Shape::Other { other } => Ok(TrainTarget::Other { name: other.name }),
        }
    }
}

/// The forges the policy names, by host. Membership is decided on the HOST, never
/// on a substring: a local remote called `github-mirror` is not github.com, and a
/// substring test would route its pushes to a public forge.
const PUBLIC_FORGE_HOSTS: [(&str, &str); 4] = [
    ("gitlab.com", "gitlab.com"),
    ("github.com", "github.com"),
    ("gitlab", "gitlab.com"),
    ("github", "github.com"),
];

/// The host part of a remote name or URL, with any userinfo and path removed.
///
/// `https://oauth2:TOKEN@gitlab.com/group/proj.git` yields `gitlab.com` and the
/// TOKEN is dropped, so a credential in a remote URL cannot travel into a decision,
/// a record or MNEMOS.
fn remote_host(name: &str) -> String {
    let authority = remote_authority(name);
    match split_port(&authority) {
        Some((host, _port)) => host,
        None => authority,
    }
}

/// The host and the port of an authority, or `None` when it carries no port.
///
/// A bracketed IPv6 literal (`[2001:db8::1]:8443`) has colons of its own, so the
/// split happens after the closing bracket and nowhere else: splitting the literal
/// at its first colon yields `[2001:db8`, which is not a host.
fn split_port(authority: &str) -> Option<(String, String)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let literal = format!("[{}]", rest.get(..close)?);
        return match rest.get(close + 1..)?.strip_prefix(':') {
            Some(port) if !port.is_empty() => Some((literal, port.to_string())),
            _ => Some((literal, String::new())),
        };
    }
    authority
        .rsplit_once(':')
        .filter(|(_host, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        .map(|(host, port)| (host.to_string(), port.to_string()))
}

/// The endpoint a remote names: host, plus the port when one is written.
///
/// The port is kept because it identifies the endpoint. `gitlab.internal:8443` and
/// `gitlab.internal:22` are two different servers, and an approval prompt that says
/// only `gitlab.internal` cannot tell an operator which one they are approving.
///
/// The colon is read as a PORT only when what follows it is numeric. SCP syntax
/// (`git@github.com:group/repo.git`) also uses a colon, and there it separates the
/// host from the PATH — reading it as a port would leave `group` as the host.
fn remote_authority(name: &str) -> String {
    let trimmed = name.trim();
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_userinfo = match after_scheme.rsplit_once('@') {
        Some((_, host)) => host,
        None => after_scheme,
    };
    // Splitting on `/` alone leaves an SCP path glued to the host, so
    // `github.com:group` matched neither forge and a public forge read as a
    // private remote.
    // A bracketed IPv6 literal is its own authority and its own colon story:
    // `[2001:db8::1]:8443`. Handling it first is what keeps the port split below
    // from cutting the literal at its own first colon.
    if let Some(rest) = without_userinfo.strip_prefix('[')
        && let Some(close) = rest.find(']')
        && let Some(inside) = rest.get(..close)
        && let Some(after) = rest.get(close + 1..)
    {
        let literal = format!("[{inside}]");
        let port = after
            .split_once('/')
            .map_or_else(|| after.to_string(), |(port, _)| port.to_string());
        return match port.strip_prefix(':') {
            Some(port) if !port.is_empty() => format!("{literal}:{port}").to_ascii_lowercase(),
            _ => literal.to_ascii_lowercase(),
        };
    }
    let authority = without_userinfo
        .split_once(':')
        .map_or_else(
            || without_userinfo.split('/').next().unwrap_or("").to_string(),
            |(head, tail)| match tail.split_once('/') {
                Some((port, _path))
                    if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) =>
                {
                    format!("{head}:{port}")
                }
                _ => head.to_string(),
            },
        )
        .to_ascii_lowercase();
    authority.trim().to_string()
}

impl TrainTarget {
    pub fn parse(name: &str) -> TrainTarget {
        let host = remote_host(name);
        if matches!(
            host.as_str(),
            CANONICAL_REMOTE | "argonas_bare" | "git_host-bare"
        ) {
            return TrainTarget::GitHost;
        }
        for (candidate, canonical) in PUBLIC_FORGE_HOSTS {
            if host == candidate {
                return TrainTarget::PublicForge {
                    // The canonical name, plus the port when one was written: a
                    // self-hosted forge on 8443 is a different endpoint from the
                    // same host on 22, and an approval that names only the host
                    // cannot tell an operator which one they are approving.
                    host: match split_port(&remote_authority(name)) {
                        Some((_, port)) if !port.is_empty() => format!("{canonical}:{port}"),
                        _ => canonical.to_string(),
                    },
                };
            }
        }
        TrainTarget::Other {
            name: remote_authority(name),
        }
    }

    pub fn is_argonas(&self) -> bool {
        matches!(self, TrainTarget::GitHost)
    }

    /// Whether a write here leaves the fleet.
    pub fn is_outward(&self) -> bool {
        !self.is_argonas()
    }

    /// The outward action kind this target implies, in `outward_send`'s closed
    /// set. A push is `push_public_forge`; a merge request is `pr_open`.
    pub fn outward_kind(&self, opens_mr: bool) -> &'static str {
        if opens_mr {
            "pr_open"
        } else {
            match self {
                TrainTarget::GitHost => unreachable!("GIT_HOST is not outward"),
                _ => "push_public_forge",
            }
        }
    }
}

/// The recorded measurements for one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainRecord {
    /// The repository name, as recorded.
    pub repo: String,
    /// The branch under consideration.
    pub branch: String,
    /// The bucket the merge-train classifier put it in.
    pub bucket: TrainBucket,
    /// Where the write would land.
    pub target: TrainTarget,
    /// The sha the branch points at. Required for a fast-forward, because a
    /// fast-forward with no sha to push is not a fast-forward.
    #[serde(default)]
    pub sha: String,
    /// Whether the run would also open a merge request.
    #[serde(default)]
    pub opens_mr: bool,
    /// Commits the branch is ahead of `main`.
    #[serde(default)]
    pub ahead: u32,
    /// Commits it is behind.
    #[serde(default)]
    pub behind: u32,
    /// Files the branch deletes that `main` has since modified.
    #[serde(default)]
    pub clobbered: u32,
    /// The recorded failure reasons for this repository this cycle. Empty means
    /// the cycle ran for this repo; non-empty means it did not finish, and the
    /// reasons travel with the decision so the record says *why* rather than
    /// logging a bare "run failed".
    #[serde(default)]
    pub failures: Vec<String>,
}

/// The whole cycle's worth of inputs.
///
/// Every default is the fail-closed one: no repository, no cadence floor (which
/// `interval()` reads as the daily default), the public-forge path **off**, no
/// push event and no record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrainFacts {
    /// The repository this decision is about. The trigger event carries the repo
    /// envelope around the measurement.
    #[serde(default)]
    pub repo: String,
    /// Seconds since the last recorded run. `None` means there has never been
    /// one, which is not "zero seconds ago".
    #[serde(default)]
    pub last_run_ago_secs: Option<f64>,
    /// The operator's cadence floor. Defaults to [`MIN_INTERVAL_SECS`] when
    /// absent, so an absent record means the floor, not no floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_interval_secs: Option<f64>,
    /// The explicit opt-in for emitting ANY outward request. **Off unless a record
    /// says otherwise.**
    ///
    /// Named for what it gates rather than for the case it was first written
    /// against: merge-train writes only GIT_HOST directly, so every other remote — a
    /// public forge or a private one — is outward by definition, and this decides
    /// whether the engine asks for it at all. Gating only the forges would leave the
    /// private remotes ungated by anything.
    ///
    /// `opt_in_public_forge` is accepted as an alias, so an operator who has already
    /// set the old name does not have it silently ignored — which would read as the
    /// opt-in being OFF.
    #[serde(default, alias = "opt_in_public_forge")]
    pub opt_in_outward_requests: bool,
    /// Whether the run opened with a recorded push event rather than a timer.
    /// A push event is a legitimate reason to run sooner than the floor.
    #[serde(default)]
    pub on_push_event: bool,
    /// The branch measurements.
    #[serde(default)]
    pub record: Option<TrainRecord>,
}

impl TrainFacts {
    /// The cadence floor in force.
    pub fn interval(&self) -> f64 {
        match self.min_interval_secs {
            Some(secs) if secs > 0.0 => secs,
            // An absent or nonsensical floor is the daily default, never zero:
            // reading a missing floor as "no floor" is how a 5-minute timer came
            // to run 300 times a day.
            _ => MIN_INTERVAL_SECS,
        }
    }

    fn cadence_reason(&self) -> Option<String> {
        if self.on_push_event {
            return None;
        }
        let Some(ago) = self.last_run_ago_secs else {
            return None; // never run: the floor does not apply
        };
        let floor = self.interval();
        if ago < floor {
            return Some(format!(
                "cadence: last run {ago:.0}s ago, floor {floor:.0}s"
            ));
        }
        None
    }
}

/// The outcome shapes the SOP routes on.
///
/// The repository and branch are NOT repeated inside each variant: they are
/// carried once on [`TrainOutcome`], so a record cannot disagree with itself about
/// which branch it is about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum TrainDecision {
    /// Advance `main` to this sha on GIT_HOST. The only write merge-train makes
    /// without an operator.
    FastForward { sha: String, target: String },
    /// Wait for the cadence. Nothing is recorded as done.
    Defer { until_secs: f64, reason: String },
    /// Nothing to do for this branch.
    NoAction,
    /// Legitimate work that a human must do, recorded with its reason.
    Hold { reason: String },
    /// This would leave the fleet. It becomes a request for `outward_send`, which
    /// requires operator approval. The decision never names a public-forge push
    /// it intends to perform.
    RouteOutward { kind: String, target: String },
    /// A human looks at this one.
    Escalate { reason: String },
}

impl TrainDecision {
    /// The wire name, which is also the `decision` key the SOP routes on.
    pub fn kind(&self) -> &'static str {
        match self {
            TrainDecision::FastForward { .. } => "fast_forward",
            TrainDecision::Defer { .. } => "defer",
            TrainDecision::NoAction => "no_action",
            TrainDecision::Hold { .. } => "hold",
            TrainDecision::RouteOutward { .. } => "route_outward",
            TrainDecision::Escalate { .. } => "escalate",
        }
    }

    /// Whether the run writes to a repository. Only the fast-forward does.
    pub fn writes_to_git(&self) -> bool {
        matches!(self, TrainDecision::FastForward { .. })
    }

    /// Whether the decision needs an operator, either as an approval or as the
    /// person who does the work.
    pub fn requires_operator(&self) -> bool {
        matches!(
            self,
            TrainDecision::RouteOutward { .. } | TrainDecision::Escalate { .. }
        )
    }
}

impl std::fmt::Display for TrainDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind())
    }
}

/// The whole decision: the outcome plus the recorded failures it is reporting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainOutcome {
    /// The decision.
    pub decision: TrainDecision,
    /// The repository.
    pub repo: String,
    /// The branch.
    pub branch: String,
    /// The bucket the record was in, carried so the record reads the same whether
    /// the outcome is a write, a hold or an escalation.
    pub bucket: TrainBucket,
    /// The recorded failures for this repository this cycle. Carried on **every**
    /// outcome, including a successful fast-forward, because "which repo failed
    /// and why" is the thing the old `run failed` warning lost.
    #[serde(default)]
    pub recorded_failures: Vec<String>,
    /// True when the decision writes to GIT_HOST without an operator. The routing
    /// language compares scalars, so this cannot be inferred from the decision
    /// name by the SOP.
    pub needs_dispatch: bool,
    /// True when the decision is an outward request the `outward_send` SOP must
    /// adjudicate.
    pub needs_outward_send: bool,
}

/// The decision function. Pure: no clock, no git, no I/O, no model.
pub fn decide(facts: &TrainFacts) -> TrainOutcome {
    let repo = facts.repo.clone();
    let Some(record) = facts.record.clone() else {
        // No measurements at all. Refuse rather than guess a branch.
        return TrainOutcome {
            decision: TrainDecision::Escalate {
                reason: "no branch record for this cycle; refusing to decide without one"
                    .to_string(),
            },
            repo,
            branch: String::new(),
            bucket: TrainBucket::Done,
            recorded_failures: Vec::new(),
            needs_dispatch: false,
            needs_outward_send: false,
        };
    };

    let branch = record.branch.clone();
    let bucket = record.bucket;
    let failures = record.failures.clone();
    let wrap = |decision: TrainDecision| -> TrainOutcome {
        let kind = decision.kind();
        TrainOutcome {
            decision,
            repo: repo.clone(),
            branch: branch.clone(),
            bucket,
            recorded_failures: failures.clone(),
            needs_dispatch: kind == "fast_forward",
            needs_outward_send: kind == "route_outward",
        }
    };

    // The MEASUREMENT names the repository. A cycle envelope and a branch record
    // that disagree are two claims about one repository, and the record is the one
    // the git commands were actually run against — so its name is the one carried.
    // The disagreement is itself a finding, not a detail to drop.
    if !facts.repo.is_empty() && facts.repo != record.repo {
        return wrap(TrainDecision::Escalate {
            reason: format!(
                "the cycle names {} but the branch record names {}; refusing to act on a record \
                 with two names",
                facts.repo, record.repo
            ),
        });
    }

    // Rule 1: a repository that failed this cycle is not written to, and its
    // reasons travel with the escalation. Checked BEFORE the cadence floor, and the
    // order is the point: a `defer` on a repository that failed last cycle means
    // the operator does not hear about the failure until the floor expires, which
    // is how a broken mirror disappears for a day.
    if !record.failures.is_empty() {
        return wrap(TrainDecision::Escalate {
            reason: format!(
                "{} recorded failure(s) this cycle, so nothing is written: {}",
                record.failures.len(),
                record.failures.join("; ")
            ),
        });
    }

    // Rule 2: cadence. A fast loop defers rather than repeatedly deciding about
    // branches it already decided about.
    if let Some(reason) = facts.cadence_reason() {
        return wrap(TrainDecision::Defer {
            until_secs: (facts.interval() - facts.last_run_ago_secs.unwrap_or(0.0)).max(0.0),
            reason,
        });
    }

    // Rule 6 first among the buckets: with no merge base there is nothing to
    // compute, and a fast-forward would be a guess.
    if bucket == TrainBucket::NoBase {
        return wrap(TrainDecision::Escalate {
            reason: "no merge base with main; a human has to decide what this branch is"
                .to_string(),
        });
    }

    if bucket == TrainBucket::Done {
        return wrap(TrainDecision::NoAction);
    }

    // The write cases. Everything except a canonical fast-forward is outward.
    let write_to_public = record.opens_mr || record.target.is_outward();
    if bucket == TrainBucket::FastForward && !write_to_public {
        if record.sha.trim().is_empty() {
            return wrap(TrainDecision::Escalate {
                reason: "classified fast-forward with no sha to advance main to".to_string(),
            });
        }
        return wrap(TrainDecision::FastForward {
            sha: record.sha.trim().to_string(),
            target: CANONICAL_REMOTE.to_string(),
        });
    }

    // Rule 6 first, whatever the target. `divergent` and `conflict` are buckets the
    // classifier built precisely because the branch is NOT fit to land as it stands:
    // a large divergence, a clobbered file, or a merge that conflicts. Routing one
    // of those outward asks an operator to approve a forge action for a branch the
    // same decision has just called broken — and the outward request carries an
    // action kind and a target, not `ahead`/`behind`/`clobbered`, so the operator is
    // shown none of the reason it is a salvage job. The hold below reports those
    // numbers, so it is the record that belongs to them.
    //
    // Only a fast-forward is routable outward at all. A `cherry_pick` candidate is
    // a human's salvage job in this SOP's own words (rule 6), so offering it to a
    // forge would be this engine asking for an approval it has already decided is
    // not ready — and the hold below reports the stats a forge request has no field
    // for.
    if bucket != TrainBucket::FastForward {
        let stats = format!(
            "ahead={} behind={} clobbered={}",
            record.ahead, record.behind, record.clobbered
        );
        return wrap(TrainDecision::Hold {
            reason: format!(
                "{bucket} bucket on {} ({stats}) is a human's salvage job, never a forge action",
                describe_target(&record)
            ),
        });
    }

    // Rules 4 and 5. A public-forge push or MR is an outward action, and the
    // opt-in decides whether the request is emitted at all.
    if write_to_public {
        let target = describe_target(&record);
        let kind = record.target.outward_kind(record.opens_mr);
        if !facts.opt_in_outward_requests {
            return wrap(TrainDecision::Hold {
                reason: format!(
                    "would {kind} on {target}; the public-forge path is off by default \
                     (opt_in_outward_requests=false), so no outward request was emitted"
                ),
            });
        }
        return wrap(TrainDecision::RouteOutward {
            kind: kind.to_string(),
            target,
        });
    }

    // Rule 5: a canonical, non-fast-forward bucket is a human's salvage job.
    let stats = format!(
        "ahead={} behind={} clobbered={}",
        record.ahead, record.behind, record.clobbered
    );
    wrap(TrainDecision::Hold {
        reason: format!("{bucket} bucket on {CANONICAL_REMOTE} ({stats}) is a human's salvage job"),
    })
}

fn describe_target(record: &TrainRecord) -> String {
    match &record.target {
        TrainTarget::GitHost => CANONICAL_REMOTE.to_string(),
        TrainTarget::PublicForge { host } => host.clone(),
        TrainTarget::Other { name } => name.clone(),
    }
}

/// `merge_train.decide` capability. A pure function exposed as a step, with the
/// same shape as `hive_doctor_triage.decide`.
pub struct MergeTrainDecideCapability;

impl MergeTrainDecideCapability {
    pub const ID: &'static str = "merge_train.decide";
}

impl SopCapability for MergeTrainDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic merge-train decision over the recorded branch measurements",
            deterministic: true,
            idempotent: true,
            reversible: true,
            supports_retry: true,
            required_permissions: Vec::new(),
            input_schema: Some(json!({
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": {
                        "type": "object",
                        "required": ["record"],
                        "description": "the merge-train cycle's measured record IS the run payload at step 1",
                        "properties": {
                            "repo": { "type": "string" },
                            "last_run_ago_secs": { "type": "number" },
                            "opt_in_outward_requests": { "type": "boolean", "description": "alias: opt_in_public_forge" },
                            "on_push_event": { "type": "boolean" },
                            "record": {
                                "type": "object",
                                "required": ["repo", "branch", "bucket", "target"],
                                "properties": {
                                    "repo": { "type": "string" },
                                    "branch": { "type": "string" },
                                    "bucket": { "type": "string" },
                                    "target": { "type": "string" },
                                    "sha": { "type": "string" },
                                    "opens_mr": { "type": "boolean" },
                                    "ahead": { "type": "integer" },
                                    "behind": { "type": "integer" },
                                    "clobbered": { "type": "integer" },
                                    "failures": { "type": "array", "items": { "type": "string" } }
                                }
                            }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["decision", "repo", "branch", "bucket", "recorded_failures", "needs_dispatch", "needs_outward_send"],
                "properties": {
                    "decision": { "type": "object", "description": "the tagged decision: {decision: fast_forward|defer|no_action|hold|route_outward|escalate, ...}" },
                    "repo": { "type": "string" },
                    "branch": { "type": "string" },
                    "bucket": { "type": "string" },
                    "recorded_failures": { "type": "array", "items": { "type": "string" } },
                    "needs_dispatch": { "type": "boolean" },
                    "needs_outward_send": { "type": "boolean" }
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
            json!({"facts": input.get("input").unwrap_or(&input), "decision": output}).to_string(),
        );
        Ok(CapabilityResult::success(output))
    }
}

/// Read the cycle's facts from the step input: the piped run payload or the
/// authored plane, never both. **The measurement is the payload** — at step 1 the
/// engine hands the decision the trigger event verbatim — under `record`,
/// because the cycle carries a repo envelope and a cadence around it.
fn resolve_facts(input: &Value) -> std::result::Result<TrainFacts, String> {
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "merge_train.decide",
            "record",
            "the cycle's measured record IS the run payload; pipe it or set it in the step's `with`",
        )
    })?;
    serde_json::from_value(source)
        .map_err(|error| format!("merge_train.decide: the cycle record is malformed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(bucket: TrainBucket, target: &str) -> TrainRecord {
        TrainRecord {
            repo: "graeae-hive".to_string(),
            branch: "hive/wip-2026-10-22".to_string(),
            bucket,
            target: TrainTarget::parse(target),
            sha: "abc123".to_string(),
            opens_mr: false,
            ahead: 3,
            behind: 0,
            clobbered: 0,
            failures: Vec::new(),
        }
    }

    fn facts(record: TrainRecord) -> TrainFacts {
        TrainFacts {
            repo: record.repo.clone(),
            record: Some(record),
            last_run_ago_secs: Some(MIN_INTERVAL_SECS * 2.0),
            ..TrainFacts::default()
        }
    }

    /// Rule 3, the one write merge-train may make: a canonical fast-forward needs
    /// nobody's approval.
    #[test]
    fn a_fast_forward_to_argonas_is_the_only_unattended_write() {
        let outcome = decide(&facts(record(TrainBucket::FastForward, "git_host")));
        assert_eq!(
            outcome.decision,
            TrainDecision::FastForward {
                sha: "abc123".to_string(),
                target: "git_host".to_string(),
            }
        );
        assert_eq!(outcome.repo, "graeae-hive");
        assert_eq!(outcome.branch, "hive/wip-2026-10-22");
        assert!(outcome.needs_dispatch);
        assert!(!outcome.needs_outward_send);
        assert!(!outcome.decision.requires_operator());
        assert!(outcome.decision.writes_to_git());
        assert_eq!(outcome.bucket, TrainBucket::FastForward);
    }

    /// The same fast-forward to GitLab is never a fast-forward. With the opt-in off
    /// it is a recorded hold.
    #[test]
    fn a_public_forge_push_is_off_by_default() {
        for target in [
            "gitlab",
            "https://oauth2:x@gitlab.com/group/proj.git",
            "github",
        ] {
            let mut facts = facts(record(TrainBucket::FastForward, target));
            facts.opt_in_outward_requests = false;
            let outcome = decide(&facts);
            let TrainDecision::Hold { reason } = &outcome.decision else {
                panic!("{target} must be a hold with the opt-in off: {outcome:?}");
            };
            assert!(reason.contains("off by default"), "{reason}");
            assert!(!outcome.needs_dispatch, "nothing is written");
            assert!(!outcome.needs_outward_send);
        }
        // The default really is off: a `TrainFacts::default()` carries no opt-in.
        assert!(!TrainFacts::default().opt_in_outward_requests);
    }

    /// With the opt-in on, the push becomes an *outward request*, not a push. The
    /// decision never names a write it will perform outside the fleet.
    #[test]
    fn an_enabled_public_forge_push_is_routed_outward_not_performed() {
        let mut facts = facts(record(TrainBucket::FastForward, "gitlab"));
        facts.opt_in_outward_requests = true;
        let outcome = decide(&facts);
        let TrainDecision::RouteOutward { kind, target } = &outcome.decision else {
            panic!("expected an outward route: {outcome:?}");
        };
        assert_eq!(kind, "push_public_forge");
        assert_eq!(target, "gitlab.com");
        assert!(outcome.needs_outward_send);
        assert!(
            !outcome.needs_dispatch,
            "merge-train itself writes nothing outward"
        );
        assert!(outcome.decision.requires_operator());
        assert!(!outcome.decision.writes_to_git());
    }

    /// A merge request is `pr_open` to `outward_send`, and the opt-in governs it
    /// exactly as it governs the push.
    #[test]
    fn a_merge_request_is_an_outward_action_too() {
        // A fast-forward: the only bucket that could land as it stands, and so the
        // only one a merge request can honestly be about. Every other bucket is a
        // human's salvage job and is held whatever the target and the MR flag.
        let mut row = record(TrainBucket::FastForward, "git_host");
        row.opens_mr = true;
        let mut facts = facts(row.clone());
        let held = decide(&facts);
        assert!(matches!(held.decision, TrainDecision::Hold { .. }));
        assert!(
            matches!(&held.decision, TrainDecision::Hold { reason } if reason.contains("off by default")),
            "{held:?}"
        );

        facts.opt_in_outward_requests = true;
        let routed = decide(&facts);
        assert_eq!(
            routed.decision.kind(),
            "route_outward",
            "an MR even to GIT_HOST leaves the operator's approval path"
        );
        let TrainDecision::RouteOutward { kind, .. } = &routed.decision else {
            panic!("expected an outward route");
        };
        assert_eq!(kind, "pr_open");
    }

    /// Rule 1, the cadence floor, its boundaries, and the push-event exemption.
    #[test]
    fn the_cadence_floor_defers_a_second_run_in_the_same_day() {
        let mut facts = facts(record(TrainBucket::FastForward, "git_host"));

        facts.last_run_ago_secs = Some(MIN_INTERVAL_SECS - 1.0);
        let too_soon = decide(&facts);
        let TrainDecision::Defer { reason, until_secs } = &too_soon.decision else {
            panic!("expected a defer: {too_soon:?}");
        };
        assert!(reason.contains("cadence"), "{reason}");
        assert_eq!(*until_secs, 1.0);
        assert!(!too_soon.needs_dispatch);

        facts.last_run_ago_secs = Some(MIN_INTERVAL_SECS);
        assert!(
            matches!(decide(&facts).decision, TrainDecision::FastForward { .. }),
            "exactly at the floor is not sooner than it"
        );

        // A push event is a legitimate reason to run sooner.
        facts.last_run_ago_secs = Some(60.0);
        facts.on_push_event = true;
        assert!(matches!(
            decide(&facts).decision,
            TrainDecision::FastForward { .. }
        ));

        // No previous run at all: the floor does not apply.
        facts.on_push_event = false;
        facts.last_run_ago_secs = None;
        assert!(matches!(
            decide(&facts).decision,
            TrainDecision::FastForward { .. }
        ));
    }

    /// A missing or nonsensical floor is the daily default, never zero — that is
    /// the difference between this SOP and a 5-minute timer.
    #[test]
    fn an_absent_floor_is_the_daily_default() {
        let mut facts = facts(record(TrainBucket::FastForward, "git_host"));
        facts.min_interval_secs = None;
        assert_eq!(facts.interval(), MIN_INTERVAL_SECS);

        facts.min_interval_secs = Some(0.0);
        assert_eq!(
            facts.interval(),
            MIN_INTERVAL_SECS,
            "a zero floor would let the train run every cycle"
        );

        facts.min_interval_secs = Some(-5.0);
        assert_eq!(facts.interval(), MIN_INTERVAL_SECS);

        // The old timer: every 300s. A cycle 299s after the last one is still
        // sooner than the operator's floor, so it defers.
        facts.min_interval_secs = Some(300.0);
        facts.last_run_ago_secs = Some(299.0);
        let deferred = decide(&facts);
        let TrainDecision::Defer { reason, until_secs } = &deferred.decision else {
            panic!("expected a defer: {deferred:?}");
        };
        assert!(reason.contains("floor 300s"), "{reason}");
        assert_eq!(*until_secs, 1.0);
    }

    /// Rule 2: a failed repo is not written to, and its reasons travel with the
    /// escalation — which is the whole point of the "run failed" complaint.
    #[test]
    fn a_repo_that_failed_this_cycle_is_escalated_with_its_reasons() {
        let mut row = record(TrainBucket::FastForward, "git_host");
        row.failures = vec![
            "GLTOK is not set".to_string(),
            "mirrors/pi-gen.git: fatal: unable to access remote".to_string(),
        ];
        let outcome = decide(&facts(row));
        let TrainDecision::Escalate { reason } = &outcome.decision else {
            panic!("expected an escalation: {outcome:?}");
        };
        assert!(reason.contains("GLTOK is not set"), "{reason}");
        assert!(reason.contains("pi-gen.git"), "{reason}");
        assert_eq!(outcome.recorded_failures.len(), 2);
        assert!(!outcome.needs_dispatch);
        assert!(outcome.decision.requires_operator());

        // A different repo's failure does not block this one.
        let clean = decide(&facts(record(TrainBucket::FastForward, "git_host")));
        assert!(clean.recorded_failures.is_empty());
        assert!(clean.needs_dispatch);
    }

    /// The failures are carried on every outcome, including a successful write, so
    /// the record of a cycle names what failed even when something else worked.
    #[test]
    fn recorded_failures_travel_on_every_outcome() {
        // A defer carries the array through — and the record must be CLEAN, because
        // a recorded failure outranks the cadence floor (asserted below).
        let clean_row = record(TrainBucket::CherryPick, "git_host");
        let mut facts = self::facts(clean_row.clone());
        facts.last_run_ago_secs = Some(1.0);
        let deferred = decide(&facts);
        assert!(matches!(deferred.decision, TrainDecision::Defer { .. }));
        assert!(deferred.recorded_failures.is_empty());

        // A defer would HIDE a failure from the operator until the floor expires,
        // so the failure rule is evaluated first and escalates instead.
        facts.record.as_mut().expect("a record").failures =
            vec!["fatal: could not read from remote".to_string()];
        let escalated = decide(&facts);
        assert!(matches!(escalated.decision, TrainDecision::Escalate { .. }));
        assert_eq!(escalated.recorded_failures.len(), 1);

        // A hold carries them too — so use a clean record, because a record with
        // failures escalates before it is ever bucketed.
        let held_facts = self::facts(clean_row);
        let held = decide(&held_facts);
        assert!(matches!(held.decision, TrainDecision::Hold { .. }));
        assert!(
            held.recorded_failures.is_empty(),
            "a record with no failures reports none: {:?}",
            held.recorded_failures
        );

        // And an empty array on the happy path is really empty, not borrowed.
        let clean = decide(&self::facts(record(TrainBucket::FastForward, "git_host")));
        assert!(clean.recorded_failures.is_empty());
    }

    /// Rule 5, each non-fast-forward canonical bucket, with its stats.
    #[test]
    fn a_non_fast_forward_canonical_bucket_is_a_humans_job() {
        for bucket in [
            TrainBucket::CherryPick,
            TrainBucket::Divergent,
            TrainBucket::Conflict,
        ] {
            let mut row = record(bucket, "git_host");
            row.behind = 12;
            row.clobbered = 3;
            let outcome = decide(&facts(row));
            let TrainDecision::Hold { reason } = &outcome.decision else {
                panic!("{bucket} must be a hold: {outcome:?}");
            };
            assert!(reason.contains(&bucket.to_string()), "{bucket}: {reason}");
            assert!(reason.contains("behind=12"), "{bucket}: {reason}");
            assert!(reason.contains("clobbered=3"), "{bucket}: {reason}");
            assert!(!outcome.needs_dispatch);
            assert!(!outcome.needs_outward_send);
        }
    }

    /// Rule 6, and the other "refuse rather than guess" cases.
    #[test]
    fn no_merge_base_and_no_record_escalate() {
        let no_base = decide(&facts(record(TrainBucket::NoBase, "git_host")));
        let TrainDecision::Escalate { reason } = &no_base.decision else {
            panic!("expected an escalation: {no_base:?}");
        };
        assert!(reason.contains("no merge base"), "{reason}");

        // No record at all.
        let bare = decide(&TrainFacts::default());
        assert!(matches!(bare.decision, TrainDecision::Escalate { .. }));
        assert!(!bare.needs_dispatch);

        // A fast-forward with no sha: the write would have nothing to write.
        let mut row = record(TrainBucket::FastForward, "git_host");
        row.sha = "   ".to_string();
        let outcome = decide(&facts(row));
        assert!(matches!(outcome.decision, TrainDecision::Escalate { .. }));
        assert!(!outcome.needs_dispatch);
    }

    /// Rule 3 in the negative: `done` is not a write.
    #[test]
    fn a_done_branch_is_a_no_action() {
        let outcome = decide(&facts(record(TrainBucket::Done, "git_host")));
        assert_eq!(outcome.decision, TrainDecision::NoAction);
        assert_eq!(outcome.repo, "graeae-hive");
        assert!(!outcome.needs_dispatch);
        assert!(!outcome.needs_outward_send);
        assert!(!outcome.decision.requires_operator());
        assert_eq!(outcome.bucket, TrainBucket::Done);
    }

    /// **The invariant the brief is about.** Under every combination, the decision
    /// writes to git only on GIT_HOST, and every outward outcome names an action
    /// kind rather than a push.
    #[test]
    fn merge_train_never_writes_outside_argonas() {
        for bucket in TrainBucket::ALL {
            for target in [
                "git_host",
                "gitlab",
                "github",
                "https://oauth2:tok@gitlab.com/group/proj.git",
                "some-other-remote",
            ] {
                for opens_mr in [false, true] {
                    for opt_in in [false, true] {
                        let mut row = record(bucket, target);
                        row.opens_mr = opens_mr;
                        let mut facts = facts(row);
                        facts.opt_in_outward_requests = opt_in;
                        let outcome = decide(&facts);
                        if outcome.decision.writes_to_git() {
                            let TrainDecision::FastForward { target: dest, .. } = &outcome.decision
                            else {
                                panic!("only a fast-forward writes: {outcome:?}");
                            };
                            assert_eq!(
                                dest, CANONICAL_REMOTE,
                                "{bucket} to {target} (mr={opens_mr}, opt_in={opt_in}) wrote \
                                 outside GIT_HOST"
                            );
                        }
                        if let TrainDecision::RouteOutward { kind, .. } = &outcome.decision {
                            assert!(
                                ["push_public_forge", "pr_open"].contains(&kind.as_str()),
                                "an outward route must name an outward_send action kind, got {kind}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// An unknown remote name is outward, never silently canonical.
    /// `git@github.com:group/repo.git` is how a git remote is usually written, and
    /// it has no scheme and separates the host from the path with a COLON. Splitting
    /// on `/` alone leaves the path glued to the host, so `github.com:group` matched
    /// neither forge and a public forge was treated as a private remote.
    #[test]
    fn an_scp_style_remote_yields_its_host() {
        assert_eq!(
            TrainTarget::parse("git@github.com:group/repo.git"),
            TrainTarget::PublicForge {
                host: "github.com".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("git@gitlab.com:group/sub/repo.git"),
            TrainTarget::PublicForge {
                host: "gitlab.com".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("git@private.internal:group/repo.git"),
            TrainTarget::Other {
                name: "private.internal".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("user@git_host:mnt/srv/git/x.git"),
            TrainTarget::GitHost
        );
    }

    /// A colon is a PORT when what follows it is a number and a PATH separator when
    /// it is not — those are the two things a git remote writes with one, and
    /// reading either as the other loses the endpoint an operator is approving.
    #[test]
    fn a_port_is_kept_and_an_scp_path_is_not_mistaken_for_one() {
        // A self-hosted forge on a non-default port: the port identifies the
        // endpoint, so the record keeps it and the host still classifies.
        assert_eq!(
            TrainTarget::parse("https://gitlab.internal:8443/group/repo.git"),
            TrainTarget::Other {
                name: "gitlab.internal:8443".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("ssh://git@gitlab.internal:2222/group/repo.git"),
            TrainTarget::Other {
                name: "gitlab.internal:2222".to_string()
            }
        );
        // A public forge on a port is still the public forge, and the port is kept:
        // the same host on 8443 is a different endpoint from the same host on 22.
        assert_eq!(
            TrainTarget::parse("https://gitlab.com:8443/group/repo.git"),
            TrainTarget::PublicForge {
                host: "gitlab.com:8443".to_string()
            }
        );
        // A bracketed IPv6 literal is its own authority, port and all.
        assert_eq!(
            TrainTarget::parse("ssh://git@[2001:db8::1]:8443/group/repo.git"),
            TrainTarget::Other {
                name: "[2001:db8::1]:8443".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("ssh://git@[2001:db8::1]/group/repo.git"),
            TrainTarget::Other {
                name: "[2001:db8::1]".to_string()
            }
        );
        // SCP syntax: the colon introduces the PATH, so the host is whole.
        assert_eq!(
            TrainTarget::parse("git@gitlab.com:group/repo.git"),
            TrainTarget::PublicForge {
                host: "gitlab.com".to_string()
            }
        );
        assert_eq!(
            TrainTarget::parse("git@private.internal:group/repo.git"),
            TrainTarget::Other {
                name: "private.internal".to_string()
            }
        );
    }

    /// **A salvage bucket is never routed outward**, whatever the target and
    /// whatever the merge-request flag. `divergent` and `conflict` exist because
    /// the branch is not fit to land as it stands; an outward request carries an
    /// action kind and a target and none of `ahead`/`behind`/`clobbered`, so it
    /// would put a forge action in front of an operator with the reason it is a
    /// salvage job withheld.
    #[test]
    fn a_divergent_or_conflicting_branch_is_a_salvage_job_on_any_target() {
        for bucket in [TrainBucket::Divergent, TrainBucket::Conflict] {
            for target in ["git_host", "gitlab.com", "private.internal"] {
                for opens_mr in [false, true] {
                    for opt_in in [false, true] {
                        let mut row = record(bucket, target);
                        row.opens_mr = opens_mr;
                        let mut facts = facts(row);
                        facts.opt_in_outward_requests = opt_in;
                        let outcome = decide(&facts);
                        assert_eq!(
                            outcome.decision.kind(),
                            "hold",
                            "{bucket} to {target} (mr={opens_mr}, opt_in={opt_in}) must hold"
                        );
                        assert!(!outcome.needs_outward_send, "{outcome:?}");
                        assert!(!outcome.needs_dispatch, "{outcome:?}");
                        let TrainDecision::Hold { reason } = &outcome.decision else {
                            unreachable!()
                        };
                        for carried in ["ahead=", "behind=", "clobbered="] {
                            assert!(
                                reason.contains(carried),
                                "the hold must report the stats: {reason}"
                            );
                        }
                    }
                }
            }
        }
        // A cherry-pick candidate is a salvage job too: this SOP's own rule 6 says
        // so, so offering one to a forge would contradict the rule it is applying.
        for bucket in [
            TrainBucket::CherryPick,
            TrainBucket::Divergent,
            TrainBucket::Conflict,
        ] {
            let mut facts = facts(record(bucket, "gitlab.com"));
            facts.opt_in_outward_requests = true;
            let outcome = decide(&facts);
            assert_eq!(outcome.decision.kind(), "hold", "{bucket:?}: {outcome:?}");
            assert!(!outcome.needs_outward_send, "{bucket:?}: {outcome:?}");
        }

        // And the one bucket that CAN land is still routable.
        let mut facts = facts(record(TrainBucket::FastForward, "gitlab.com"));
        facts.opt_in_outward_requests = true;
        let routed = decide(&facts);
        assert_eq!(routed.decision.kind(), "route_outward", "{routed:?}");
        assert!(routed.needs_outward_send);
    }

    /// A substring test would route `github-mirror`'s pushes to github.com. Host
    /// membership is exact, and the fleet's mirrors are named `gitlab` and `github`.
    #[test]
    fn a_public_forge_is_a_host_not_a_substring() {
        for name in ["gitlab.com", "github.com", "gitlab", "github", "GITLAB"] {
            let target = TrainTarget::parse(name);
            assert!(
                matches!(target, TrainTarget::PublicForge { .. }),
                "{name} is a public forge: {target:?}"
            );
        }
        for name in [
            "github-mirror",
            "gitlab-backup",
            "my-github-remote",
            "origin",
            "git_host-mirror",
        ] {
            let target = TrainTarget::parse(name);
            assert!(
                !matches!(target, TrainTarget::PublicForge { .. }),
                "{name} merely CONTAINS a forge name and is not one: {target:?}"
            );
        }
    }

    /// A credential in a remote URL must not travel into a decision, a record or
    /// MNEMOS. The old substring test carried the whole URL into `Other{name}`.
    #[test]
    fn a_credential_in_a_remote_url_is_stripped() {
        let target = TrainTarget::parse("https://oauth2:TOKEN-SECRET@gitlab.com/group/proj.git");
        assert_eq!(
            target,
            TrainTarget::PublicForge {
                host: "gitlab.com".to_string()
            }
        );
        let serialized = serde_json::to_string(&target).unwrap();
        assert!(
            !serialized.contains("TOKEN-SECRET"),
            "a token must not reach the decision's output: {serialized}"
        );
        let other = TrainTarget::parse("https://bob:hunter2@private.internal/repo.git");
        assert_eq!(
            other,
            TrainTarget::Other {
                name: "private.internal".to_string()
            }
        );
        assert!(!serde_json::to_string(&other).unwrap().contains("hunter2"));
    }

    /// **The payload the EXECUTOR sends must deserialize.** `RepoOutcome.to_record()`
    /// in graeae-hive emits `target` as the remote NAME it was configured with —
    /// `"git_host"`, `"gitlab.com"`, a URL — and the derived Deserialize accepted only
    /// the literal `"git_host"`, so every other real payload failed to parse and this
    /// decision could never have run outside the one case the tests happened to use.
    /// The record is reproduced here field for field.
    #[test]
    fn the_executors_record_deserializes() {
        let payloads = [
            json!({"repo": "graeae-hive", "branch": "hive/x", "bucket": "fast_forward",
                   "target": "git_host", "sha": "abc", "opens_mr": false, "ahead": 3,
                   "behind": 0, "clobbered": 0, "failures": []}),
            json!({"repo": "graeae-hive", "branch": "hive/x", "bucket": "fast_forward",
                   "target": "gitlab.com", "sha": "abc", "opens_mr": false, "ahead": 3,
                   "behind": 0, "clobbered": 0, "failures": []}),
            json!({"repo": "graeae-hive", "branch": "hive/x", "bucket": "divergent",
                   "target": "https://oauth2:tok@gitlab.com/g/p.git", "sha": "abc",
                   "opens_mr": true, "ahead": 3, "behind": 9, "clobbered": 1,
                   "failures": ["GLTOK is not set"]}),
            // And the tagged form the decision itself emits round-trips.
            json!({"repo": "r", "branch": "hive/x", "bucket": "cherry_pick",
                   "target": {"public_forge": {"host": "github.com"}}, "sha": "abc"}),
            json!({"repo": "r", "branch": "hive/x", "bucket": "cherry_pick",
                   "target": {"other": {"name": "private.internal"}}, "sha": "abc"}),
        ];
        for payload in payloads {
            let facts: TrainFacts = serde_json::from_value(json!({
                "repo": "graeae-hive",
                "last_run_ago_secs": 200_000.0,
                "record": payload,
            }))
            .unwrap_or_else(|error| panic!("payload {payload} does not deserialize: {error}"));
            let outcome = decide(&facts);
            assert!(
                !outcome.repo.is_empty() && !outcome.branch.is_empty(),
                "a payload that parses must decide: {outcome:?}"
            );
        }
        // The token in the URL never survives into the decision.
        let with_token: TrainFacts = serde_json::from_value(json!({
            "repo": "r", "last_run_ago_secs": 200_000.0,
            "record": {"repo": "r", "branch": "hive/x", "bucket": "fast_forward",
                       "target": "https://oauth2:tok@gitlab.com/g/p.git", "sha": "abc"}
        }))
        .expect("parses");
        let serialized = serde_json::to_string(&decide(&with_token)).unwrap();
        assert!(!serialized.contains("tok@"), "{serialized}");
    }

    /// A cycle envelope and a branch record that name different repositories are two
    /// claims about one repository. The record is the one git was run against.
    #[test]
    fn a_record_naming_another_repository_escalates() {
        let mut row = record(TrainBucket::FastForward, "git_host");
        row.repo = "graeae-hive".to_string();
        let mut facts = facts(row);
        facts.repo = "some-other-repo".to_string();
        let decision = decide(&facts);
        let TrainDecision::Escalate { reason, .. } = &decision.decision else {
            panic!("two names must escalate: {decision:?}");
        };
        assert!(reason.contains("some-other-repo"), "{reason}");
        assert!(reason.contains("graeae-hive"), "{reason}");
        assert!(!decision.needs_dispatch);

        // Agreement, and an absent envelope name, are both fine.
        facts.repo = "graeae-hive".to_string();
        assert!(decide(&facts).needs_dispatch);
        facts.repo = String::new();
        assert!(decide(&facts).needs_dispatch);
    }

    /// The opt-in gates EVERY outward request, because merge-train writes only
    /// GIT_HOST directly — a private remote is outward by the same definition.
    #[test]
    fn the_opt_in_gates_every_outward_remote_not_only_the_forges() {
        let mut facts = facts(record(TrainBucket::FastForward, "private.internal"));
        facts.opt_in_outward_requests = false;
        let held = decide(&facts);
        let TrainDecision::Hold { reason } = &held.decision else {
            panic!("a private remote with the opt-in off must be held: {held:?}");
        };
        assert!(reason.contains("private.internal"), "{reason}");
        assert!(reason.contains("off by default"), "{reason}");

        facts.opt_in_outward_requests = true;
        let routed = decide(&facts);
        assert_eq!(routed.decision.kind(), "route_outward");
        assert!(routed.needs_outward_send);
        assert!(!routed.needs_dispatch);
    }

    /// The opt-in's earlier name still works, so an operator who set it is not
    /// silently running with it OFF.
    #[test]
    fn the_earlier_opt_in_name_is_still_accepted() {
        let facts: TrainFacts = serde_json::from_value(json!({
            "repo": "graeae-hive",
            "last_run_ago_secs": 200_000.0,
            "opt_in_public_forge": true,
            "record": {
                "repo": "graeae-hive",
                "branch": "hive/x",
                "bucket": "fast_forward",
                "target": "gitlab.com",
                "sha": "abc"
            }
        }))
        .expect("the alias must parse");
        assert!(facts.opt_in_outward_requests);
        let outcome = decide(&facts);
        assert_eq!(outcome.decision.kind(), "route_outward");
    }

    #[test]
    fn target_parsing_treats_only_argonas_as_canonical() {
        assert!(TrainTarget::parse("git_host").is_argonas());
        assert!(TrainTarget::parse("  GIT_HOST  ").is_argonas());
        assert!(TrainTarget::parse("argonas_bare").is_argonas());
        for name in ["gitlab", "GITLAB", "gitlab.com", "github", "origin", ""] {
            assert!(
                TrainTarget::parse(name).is_outward(),
                "{name:?} must not read as canonical"
            );
        }
        assert_eq!(
            TrainTarget::parse("origin"),
            TrainTarget::Other {
                name: "origin".to_string()
            }
        );
    }

    /// The decision is a function of the recorded facts.
    #[test]
    fn the_decision_is_deterministic() {
        let row = record(TrainBucket::CherryPick, "gitlab");
        let facts = facts(row);
        let first = decide(&facts);
        assert_eq!(first, decide(&facts));
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&decide(&facts)).unwrap()
        );
    }

    #[test]
    fn the_policy_constants_are_the_policy() {
        assert_eq!(MIN_INTERVAL_SECS, 86_400.0);
        assert_eq!(CANONICAL_REMOTE, "git_host");
        assert_eq!(TrainBucket::ALL.len(), 6);
        for bucket in TrainBucket::ALL {
            assert!(!bucket.label().is_empty());
            assert_eq!(TrainBucket::label(bucket), bucket.label());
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
    fn capability_decides_from_a_piped_cycle_payload() {
        let input = json!({
            "input": {
                "repo": "graeae-hive",
                "last_run_ago_secs": 200000,
                "record": {
                    "repo": "graeae-hive",
                    "branch": "hive/wip",
                    "bucket": "fast_forward",
                    "target": "git_host",
                    "sha": "deadbeef"
                }
            }
        });
        let out = MergeTrainDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.output["decision"]["decision"], "fast_forward");
        assert_eq!(out.output["decision"]["sha"], "deadbeef");
        assert_eq!(out.output["needs_dispatch"], true);
        assert_eq!(out.output["bucket"], "fast_forward");
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_record() {
        let out = MergeTrainDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("no record"));

        let out = MergeTrainDecideCapability
            .execute(ctx(), json!({"input": {"record": {"repo": "r"}}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));

        let out = MergeTrainDecideCapability
            .execute(ctx(), json!({"repo": "r", "input": {"repo": "r"}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("exactly one"));
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        let schema = MergeTrainDecideCapability.describe().output_schema.unwrap();
        let rows: Vec<TrainFacts> = vec![
            facts(record(TrainBucket::FastForward, "git_host")),
            facts(record(TrainBucket::Done, "git_host")),
            facts(record(TrainBucket::CherryPick, "gitlab")),
            facts(record(TrainBucket::NoBase, "git_host")),
            TrainFacts::default(),
        ];
        for facts in rows {
            let output = serde_json::to_value(decide(&facts)).unwrap();
            crate::sop::schema::validate_value(&schema, &output)
                .unwrap_or_else(|error| panic!("{output} violates the declared schema: {error}"));
        }
    }
}
