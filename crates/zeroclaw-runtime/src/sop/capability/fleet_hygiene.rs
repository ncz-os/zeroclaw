//! `fleet_hygiene.decide` — the deterministic decision for what a host-report
//! sweep must do about disk, tmpfs, leaked processes and a stale zoder pin.
//!
//! ## The policy, encoded exactly (operator 2026-10-22)
//!
//! 1. **Disk over 70%** → reaper retention to **3 days**, dispatched as a Hive
//!    job and **dry-run first**. Over **85%** additionally alerts the operator
//!    and marks the host "no new builds" until it recovers.
//! 2. **tmpfs used for builds** is flagged: builds on `/tmp` and friends lose
//!    their artifacts on reboot and never survive a `TMPDIR` sweep.
//! 3. **Leaked processes** in a deleted or finished job workspace get an
//!    **exact-PID** reap job — never a pattern kill. A process belonging to a
//!    **live** job, or the **shared zeroclaw daemon**, is never touched.
//! 4. **A zoder package older than its pin** keeps the pin. If the nightly has
//!    been failing for **more than 2 days**, that is an alert on top.
//! 5. **Every destructive action sits behind an `approval` step** unless the
//!    operator's standing scratch-reaper policy already covers it. That standing
//!    policy is an input, not an assumption: the decision reads it.
//!
//! ## Determinism
//!
//! No clock, no I/O, no model. The report's fields are the recorded facts; the
//! decision only compares them against the thresholds above.

use std::collections::BTreeSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// Disk at or above this fraction triggers the reaper sweep.
pub const DISK_REAPER_PCT: f64 = 70.0;

/// Disk at or above this fraction additionally blocks new builds and alerts.
pub const DISK_NO_BUILDS_PCT: f64 = 85.0;

/// The retention the reaper is given when it fires.
pub const REAPER_RETENTION_DAYS: u32 = 3;

/// A nightly failing for more than this many days is an alert.
pub const ZODER_NIGHTLY_ALERT_DAYS: u32 = 2;

/// How serious an action is, which is what the operator reads first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Recorded for the audit trail; nothing depends on it.
    Info,
    /// Should be looked at, but nothing is blocked.
    Warn,
    /// Someone is blocked or something is being destroyed.
    Critical,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Critical => "critical",
        }
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One leaked process as the sweep reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeakedProcess {
    /// The exact PID. The reap job names PIDs; it never matches a pattern.
    pub pid: u32,
    /// The workspace the process is sitting in.
    pub workspace: String,
    /// Whether that workspace has been deleted from disk.
    pub workspace_deleted: bool,
    /// Whether the job that owns it has finished.
    pub job_finished: bool,
    /// Whether the job that owns it is still live. A live job's process is
    /// never reaped, whatever its workspace looks like.
    pub job_live: bool,
    /// Whether this is the shared zeroclaw daemon, which no hygiene sweep
    /// ever touches.
    pub shared_daemon: bool,
}

/// The zoder auto-update state for a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoderUpdateStatus {
    /// Whether a pin is configured at all. Without a pin there is nothing to
    /// keep.
    #[serde(default)]
    pub pin_present: bool,
    /// The sha the pin names.
    #[serde(default)]
    pub pinned_sha: Option<String>,
    /// The sha the nightly package would install.
    #[serde(default)]
    pub package_sha: Option<String>,
    /// How many consecutive days the nightly has failed.
    #[serde(default)]
    pub nightly_failed_days: u32,
}

/// The recorded host report the decision reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostReport {
    pub host: String,
    /// Disk usage as a fraction of 1.0 (so 0.85, not 85). A percentage field
    /// invites a 100x unit mistake in the one number that decides whether a
    /// host stops building.
    #[serde(default)]
    pub disk_used_fraction: f64,
    /// tmpfs mounts (`/tmp`, `/dev/shm`, …) on which a build was found.
    #[serde(default)]
    pub tmpfs_build_mounts: Vec<String>,
    #[serde(default)]
    pub leaked: Vec<LeakedProcess>,
    /// The zoder update status, when the host runs one.
    #[serde(default)]
    pub zoder: Option<ZoderUpdateStatus>,
    /// Whether the operator's standing scratch-reaper policy covers this
    /// host's scratch space. When true, the reaper and the exact-PID reap run
    /// without a per-run approval, because the operator already approved that
    /// class of action in advance.
    #[serde(default)]
    pub standing_scratch_reaper_policy: bool,
}

impl HostReport {
    /// The leaked processes the policy says may be reaped: exact PIDs only,
    /// never a live job, never the shared daemon.
    pub fn reapable(&self) -> Vec<&LeakedProcess> {
        self.leaked
            .iter()
            .filter(|process| {
                !process.shared_daemon
                    && !process.job_live
                    && (process.workspace_deleted || process.job_finished)
            })
            .collect()
    }

    /// The leaked processes that must be left alone, with why. Present so the
    /// SOP can record what it deliberately did not do.
    pub fn protected(&self) -> Vec<&LeakedProcess> {
        self.leaked
            .iter()
            .filter(|process| {
                process.shared_daemon
                    || process.job_live
                    || !(process.workspace_deleted || process.job_finished)
            })
            .collect()
    }

    /// Whether the installed package is older than the pin, i.e. the pin names
    /// something the host is not running.
    pub fn zoder_behind_pin(&self) -> bool {
        self.zoder.as_ref().is_some_and(|zoder| {
            zoder.pin_present
                && match (&zoder.pinned_sha, &zoder.package_sha) {
                    // Different shas, both known: the pin names a build the
                    // nightly does not match, so the pin stays.
                    (Some(pinned), Some(packaged)) => pinned != packaged,
                    // A pin with nothing packaged yet is not a mismatch; the
                    // package simply has not been built.
                    (Some(_), None) => false,
                    // Without a pin there is nothing to keep.
                    (None, _) => false,
                }
        })
    }
}

/// One action the policy decided on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HygieneAction {
    /// Shrink scratch retention to [`REAPER_RETENTION_DAYS`], dry run first.
    ReapScratch {
        retention_days: u32,
        /// Always true: the policy says dry-run first, so the decision never
        /// emits a sweep that has not proven itself.
        dry_run: bool,
        /// A Hive job id, once dispatched. The decision emits the action with
        /// `None`; the dispatch step fills it in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
    },
    /// Tell the operator, and in the same breath block new builds.
    AlertOperator {
        reason: String,
        /// True when the alert also marks the host "no new builds".
        no_new_builds: bool,
    },
    /// tmpfs was used for build output.
    FlagTmpfsBuilds { mounts: Vec<String> },
    /// Reap exactly these PIDs. Never a pattern, never a wildcard.
    ReapExactPids {
        pids: Vec<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
    },
    /// Keep the pin; do not roll forward to the nightly package.
    KeepZoderPin { pinned_sha: String },
    /// The nightly has been failing too long, on top of a kept pin.
    NightlyFailing { failed_days: u32 },
}

impl HygieneAction {
    /// How serious the action is.
    pub fn severity(&self) -> Severity {
        match self {
            HygieneAction::FlagTmpfsBuilds { .. } | HygieneAction::KeepZoderPin { .. } => {
                Severity::Info
            }
            HygieneAction::ReapScratch { .. }
            | HygieneAction::ReapExactPids { .. }
            | HygieneAction::NightlyFailing { .. } => Severity::Warn,
            HygieneAction::AlertOperator { .. } => Severity::Critical,
        }
    }

    /// Whether performing this action destroys something: files, or a running
    /// process. Only destructive actions need the `approval` step.
    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            HygieneAction::ReapScratch { .. } | HygieneAction::ReapExactPids { .. }
        )
    }
}

/// The whole decision: the ordered action list plus whether the run must stop
/// for an operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HygieneDecision {
    /// The host the report was about.
    pub host: String,
    /// The actions, most severe first, in a deterministic order within each
    /// severity.
    pub actions: Vec<HygieneAction>,
    /// True when at least one destructive action needs an `approval` step
    /// before it runs.
    pub requires_approval: bool,
    /// True when the action list contains a destructive action at all, whether
    /// or not it is already covered by the standing policy. Carried as its own
    /// output rather than left to an authoring surface to infer from
    /// `actions`, because the routing language compares scalars only: there is
    /// no condition that can ask "is this list non-empty".
    pub needs_dispatch: bool,
    /// True when the operator must be told, whether or not an approval is
    /// pending.
    pub requires_operator: bool,
    /// PIDs the sweep deliberately left alone, so the record shows the
    /// protected set rather than only the acted-on one.
    pub protected_pids: Vec<u32>,
}

/// The decision function. Pure: no clock, no I/O, no model.
pub fn decide(report: &HostReport) -> HygieneDecision {
    let mut actions: Vec<HygieneAction> = Vec::new();

    // Rule 1: the reaper, then the no-new-builds block and the alert above it.
    if report.disk_used_fraction * 100.0 > DISK_REAPER_PCT {
        actions.push(HygieneAction::ReapScratch {
            retention_days: REAPER_RETENTION_DAYS,
            dry_run: true,
            job_id: None,
        });
    }
    if report.disk_used_fraction * 100.0 > DISK_NO_BUILDS_PCT {
        actions.push(HygieneAction::AlertOperator {
            reason: format!(
                "{:.1}% disk used on {}: no new builds until it recovers",
                report.disk_used_fraction * 100.0,
                report.host
            ),
            no_new_builds: true,
        });
    }

    // Rule 2: flag, never act. Builds on tmpfs are not a hygiene action, they
    // are a mistake to surface.
    if !report.tmpfs_build_mounts.is_empty() {
        actions.push(HygieneAction::FlagTmpfsBuilds {
            mounts: report.tmpfs_build_mounts.clone(),
        });
    }

    // Rule 3: exact PIDs only. The reapable set already excludes live jobs and
    // the shared daemon, so the PIDs here are exactly what may be killed.
    let reapable: BTreeSet<u32> = report.reapable().iter().map(|p| p.pid).collect();
    if !reapable.is_empty() {
        actions.push(HygieneAction::ReapExactPids {
            pids: reapable.into_iter().collect(),
            job_id: None,
        });
    }

    // Rule 4: keep the pin; alert when the nightly has been down long enough.
    if report.zoder_behind_pin()
        && let Some(zoder) = report.zoder.as_ref()
        && let Some(pinned) = zoder.pinned_sha.as_ref()
    {
        actions.push(HygieneAction::KeepZoderPin {
            pinned_sha: pinned.clone(),
        });
        if zoder.nightly_failed_days > ZODER_NIGHTLY_ALERT_DAYS {
            actions.push(HygieneAction::NightlyFailing {
                failed_days: zoder.nightly_failed_days,
            });
        }
    }

    // Most severe first; ties keep the order the policy evaluated them in,
    // which `sort_by_key` (stable) preserves.
    actions.sort_by_key(|action| std::cmp::Reverse(action.severity()));

    let covered = report.standing_scratch_reaper_policy;
    let needs_dispatch = actions.iter().any(|action| action.is_destructive());
    let requires_approval = needs_dispatch && !covered;
    let requires_operator = actions
        .iter()
        .any(|action| matches!(action.severity(), Severity::Critical | Severity::Warn))
        || requires_approval;

    HygieneDecision {
        host: report.host.clone(),
        actions,
        requires_approval,
        needs_dispatch,
        requires_operator,
        protected_pids: report
            .protected()
            .iter()
            .map(|process| process.pid)
            .collect(),
    }
}

/// `fleet_hygiene.decide` capability. A pure function exposed as a step, with the
/// same shape as `review.decide`.
pub struct FleetHygieneDecideCapability;

impl FleetHygieneDecideCapability {
    pub const ID: &'static str = "fleet_hygiene.decide";
}

impl SopCapability for FleetHygieneDecideCapability {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Deterministic fleet-hygiene action list over the recorded host report",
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
                        "required": ["host"],
                        "description": "the host report IS the run payload at step 1",
                        "properties": {
                            "host": { "type": "string" },
                            "disk_used_fraction": { "type": "number", "description": "a fraction of 1.0, not a percentage" },
                            "tmpfs_build_mounts": { "type": "array", "items": { "type": "string" } },
                            "standing_scratch_reaper_policy": { "type": "boolean" }
                        }
                    }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["host", "actions"],
                "properties": {
                    "host": { "type": "string" },
                    "actions": { "type": "array", "items": { "type": "object" }, "description": "ordered, most severe first" },
                    "requires_approval": { "type": "boolean" },
                    "needs_dispatch": { "type": "boolean" },
                    "requires_operator": { "type": "boolean" },
                    "protected_pids": { "type": "array", "items": { "type": "integer" }, "description": "pids the policy deliberately left alone" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let report = match resolve_report(&input) {
            Ok(report) => report,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        Ok(CapabilityResult::success(
            serde_json::to_value(decide(&report)).map_err(anyhow::Error::msg)?,
        ))
    }
}

/// Read the report from the step input: the piped run payload, or the authored
/// plane when there is no payload. **The report IS the payload** — at step 1 the
/// engine hands the decision the trigger event verbatim (`step_input_value`),
/// which is the host report itself, not a wrapper holding one. Extracting a
/// `report` key here would read `Null` off a well-formed trigger.
///
/// Exactly one source, or the step fails rather than deciding over a merge
/// nobody authored. An authored plane is any key OTHER than the `input` frame
/// the engine adds, so a `with: {}` step is payload-only and a `with: {...}`
/// step is authored-only.
fn resolve_report(input: &Value) -> std::result::Result<HostReport, String> {
    let source = super::single_source(input).map_err(|error| {
        error.message(
            "fleet_hygiene.decide",
            "report",
            "the host report IS the run payload; pipe it or set it in the step's `with`",
        )
    })?;
    serde_json::from_value(source)
        .map_err(|error| format!("fleet_hygiene.decide: host report is malformed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> HostReport {
        HostReport {
            host: "host_a".to_string(),
            disk_used_fraction: 0.10,
            tmpfs_build_mounts: Vec::new(),
            leaked: Vec::new(),
            zoder: None,
            standing_scratch_reaper_policy: false,
        }
    }

    fn leak(pid: u32) -> LeakedProcess {
        LeakedProcess {
            pid,
            workspace: "/srv/worktrees/gone".to_string(),
            workspace_deleted: true,
            job_finished: true,
            job_live: false,
            shared_daemon: false,
        }
    }

    fn kinds(decision: &HygieneDecision) -> Vec<&'static str> {
        decision
            .actions
            .iter()
            .map(|action| match action {
                HygieneAction::ReapScratch { .. } => "reap_scratch",
                HygieneAction::AlertOperator { .. } => "alert_operator",
                HygieneAction::FlagTmpfsBuilds { .. } => "flag_tmpfs_builds",
                HygieneAction::ReapExactPids { .. } => "reap_exact_pids",
                HygieneAction::KeepZoderPin { .. } => "keep_zoder_pin",
                HygieneAction::NightlyFailing { .. } => "nightly_failing",
            })
            .collect()
    }

    #[test]
    fn a_healthy_host_produces_no_actions() {
        let decision = decide(&report());
        assert!(decision.actions.is_empty(), "{decision:?}");
        assert!(!decision.requires_approval);
        assert!(!decision.needs_dispatch);
        assert!(!decision.requires_operator);
        assert_eq!(decision.host, "host_a");
    }

    /// Rule 1, both thresholds and both boundaries.
    #[test]
    fn disk_over_seventy_reaps_and_over_eighty_five_blocks_builds() {
        let mut over = report();
        over.disk_used_fraction = 0.71;
        let decision = decide(&over);
        assert_eq!(kinds(&decision), vec!["reap_scratch"]);
        let HygieneAction::ReapScratch {
            retention_days,
            dry_run,
            job_id,
        } = &decision.actions[0]
        else {
            panic!("expected the reaper");
        };
        assert_eq!(*retention_days, REAPER_RETENTION_DAYS);
        assert!(*dry_run, "the policy says dry-run first");
        assert!(
            job_id.is_none(),
            "the decision emits the action, not a dispatch"
        );

        over.disk_used_fraction = 0.86;
        let decision = decide(&over);
        assert_eq!(kinds(&decision), vec!["alert_operator", "reap_scratch"]);
        let HygieneAction::AlertOperator { no_new_builds, .. } = &decision.actions[0] else {
            panic!("expected the alert");
        };
        assert!(no_new_builds);
    }

    /// Exactly at a threshold the rule does not fire; just over, it does.
    #[test]
    fn the_disk_thresholds_are_strictly_greater_than() {
        let mut at = report();
        at.disk_used_fraction = DISK_REAPER_PCT / 100.0;
        assert!(decide(&at).actions.is_empty(), "70.0% is not over 70%");
        at.disk_used_fraction = DISK_NO_BUILDS_PCT / 100.0;
        assert_eq!(
            kinds(&decide(&at)),
            vec!["reap_scratch"],
            "85.0% reaps but does not block"
        );
        at.disk_used_fraction = DISK_NO_BUILDS_PCT / 100.0 + 0.001;
        assert!(kinds(&decide(&at)).contains(&"alert_operator"));
    }

    /// Rule 2, both directions.
    #[test]
    fn tmpfs_builds_are_flagged_not_reaped() {
        let mut tmpfs = report();
        tmpfs.tmpfs_build_mounts = vec!["/tmp".to_string(), "/dev/shm".to_string()];
        let decision = decide(&tmpfs);
        assert_eq!(kinds(&decision), vec!["flag_tmpfs_builds"]);
        assert!(!decision.requires_approval, "a flag destroys nothing");
        let HygieneAction::FlagTmpfsBuilds { mounts } = &decision.actions[0] else {
            panic!("expected the tmpfs flag");
        };
        assert_eq!(mounts, &vec!["/tmp".to_string(), "/dev/shm".to_string()]);

        tmpfs.tmpfs_build_mounts.clear();
        assert!(decide(&tmpfs).actions.is_empty());
    }

    /// Rule 3, every protection, both directions.
    #[test]
    fn leaked_processes_are_reaped_by_exact_pid_and_only_when_they_may_be() {
        let mut host = report();
        host.leaked = vec![
            leak(101),
            LeakedProcess {
                job_live: true,
                ..leak(102)
            },
            LeakedProcess {
                shared_daemon: true,
                ..leak(103)
            },
            LeakedProcess {
                workspace_deleted: false,
                job_finished: false,
                ..leak(104)
            },
            LeakedProcess {
                workspace_deleted: false,
                job_finished: true,
                ..leak(105)
            },
            LeakedProcess {
                workspace_deleted: true,
                job_finished: false,
                ..leak(106)
            },
        ];
        let decision = decide(&host);
        assert_eq!(kinds(&decision), vec!["reap_exact_pids"]);
        let HygieneAction::ReapExactPids { pids, .. } = &decision.actions[0] else {
            panic!("expected the reap");
        };
        assert_eq!(
            pids,
            &vec![101, 105, 106],
            "live, daemon and live-workspace PIDs are excluded"
        );
        assert_eq!(
            decision.protected_pids,
            vec![102, 103, 104],
            "the record names what it deliberately left alone"
        );
    }

    /// A reap is a set of PIDs, never a pattern: two identical command lines
    /// with different PIDs get exactly those two PIDs.
    #[test]
    fn a_reap_names_pids_not_patterns() {
        let mut host = report();
        host.leaked = vec![leak(7), leak(8)];
        let decision = decide(&host);
        let HygieneAction::ReapExactPids { pids, .. } = &decision.actions[0] else {
            panic!("expected the reap");
        };
        assert_eq!(pids, &vec![7, 8]);
        // The serialized form has no pattern field at all: the shape itself is
        // the guarantee.
        let serialized = serde_json::to_value(&decision).unwrap();
        let action = &serialized["actions"][0];
        assert!(action.get("pattern").is_none());
        assert!(action.get("match").is_none());
    }

    /// Rule 4, both directions on both halves.
    #[test]
    fn a_package_behind_its_pin_keeps_the_pin_and_alerts_on_a_long_nightly_failure() {
        let mut host = report();
        host.zoder = Some(ZoderUpdateStatus {
            pin_present: true,
            pinned_sha: Some("abc123".to_string()),
            package_sha: Some("def456".to_string()),
            nightly_failed_days: ZODER_NIGHTLY_ALERT_DAYS,
        });
        let decision = decide(&host);
        assert_eq!(kinds(&decision), vec!["keep_zoder_pin"]);
        let HygieneAction::KeepZoderPin { pinned_sha } = &decision.actions[0] else {
            panic!("expected the pin");
        };
        assert_eq!(pinned_sha, "abc123");

        host.zoder.as_mut().unwrap().nightly_failed_days = ZODER_NIGHTLY_ALERT_DAYS + 1;
        let decision = decide(&host);
        assert_eq!(
            kinds(&decision),
            vec!["nightly_failing", "keep_zoder_pin"],
            "3 failing days is more than 2"
        );
    }

    /// A matching package, or no pin, is nothing to keep.
    #[test]
    fn a_matching_package_or_no_pin_produces_no_zoder_action() {
        let mut host = report();
        host.zoder = Some(ZoderUpdateStatus {
            pin_present: true,
            pinned_sha: Some("abc123".to_string()),
            package_sha: Some("abc123".to_string()),
            nightly_failed_days: 30,
        });
        assert!(
            decide(&host).actions.is_empty(),
            "a matching package is not behind"
        );

        host.zoder = Some(ZoderUpdateStatus {
            pin_present: false,
            pinned_sha: None,
            package_sha: Some("def456".to_string()),
            nightly_failed_days: 30,
        });
        assert!(decide(&host).actions.is_empty(), "no pin, nothing to keep");

        host.zoder = Some(ZoderUpdateStatus {
            pin_present: true,
            pinned_sha: Some("abc123".to_string()),
            package_sha: None,
            nightly_failed_days: 30,
        });
        assert!(
            decide(&host).actions.is_empty(),
            "a nightly that has not produced a package yet is not a mismatch"
        );
    }

    /// Rule 5: destructive actions need approval unless the standing policy
    /// covers them; non-destructive ones never do.
    #[test]
    fn destructive_actions_are_gated_unless_the_standing_policy_covers_them() {
        let mut host = report();
        host.disk_used_fraction = 0.72;
        host.leaked = vec![leak(101)];
        let decision = decide(&host);
        assert!(decision.requires_approval, "both actions are destructive");
        assert!(decision.requires_operator);

        host.standing_scratch_reaper_policy = true;
        let covered = decide(&host);
        assert!(
            !covered.requires_approval,
            "the standing scratch-reaper policy already approved this class"
        );
        assert!(
            covered.needs_dispatch,
            "covering the approval does not remove the work: the jobs still dispatch"
        );
        assert_eq!(
            kinds(&covered),
            kinds(&decision),
            "the actions themselves do not change"
        );
    }

    /// `needs_dispatch` is true for a destructive action whether or not the
    /// standing policy covered it, and false for a report with none. It is what
    /// the SOP's switch port reads, because the condition language compares
    /// scalars and cannot ask whether an array is empty.
    #[test]
    fn needs_dispatch_is_a_scalar_the_routing_language_can_read() {
        let mut host = report();
        assert!(
            !decide(&host).needs_dispatch,
            "nothing destructive, nothing to dispatch"
        );

        host.tmpfs_build_mounts = vec!["/tmp".to_string()];
        assert!(
            !decide(&host).needs_dispatch,
            "a flag is not a dispatch: no reaper, no reap"
        );

        host.leaked = vec![leak(9)];
        assert!(decide(&host).needs_dispatch);
        host.standing_scratch_reaper_policy = true;
        assert!(decide(&host).needs_dispatch, "covered is still dispatched");
    }

    /// The standing policy covers destructive scratch actions only; a non-scratch
    /// destructive action is not covered by it.
    #[test]
    fn the_standing_policy_does_not_cover_non_destructive_escalations() {
        let mut host = report();
        host.disk_used_fraction = 0.90;
        host.standing_scratch_reaper_policy = true;
        let decision = decide(&host);
        assert!(!decision.requires_approval);
        assert!(
            decision.requires_operator,
            "blocking builds still tells the operator"
        );
    }

    /// A non-destructive report needs no approval at all.
    #[test]
    fn a_flag_only_report_never_needs_approval() {
        let mut host = report();
        host.tmpfs_build_mounts = vec!["/tmp".to_string()];
        let decision = decide(&host);
        assert!(!decision.requires_approval);
        assert!(!decision.needs_dispatch);
        assert!(!decision.requires_operator, "info is not operator-worthy");
    }

    /// Severity drives the ordering, and the ordering is deterministic.
    #[test]
    fn actions_are_ordered_most_severe_first() {
        let mut host = report();
        host.tmpfs_build_mounts = vec!["/tmp".to_string()];
        host.zoder = Some(ZoderUpdateStatus {
            pin_present: true,
            pinned_sha: Some("abc".to_string()),
            package_sha: Some("def".to_string()),
            nightly_failed_days: 9,
        });
        host.leaked = vec![leak(1)];
        host.disk_used_fraction = 0.90;
        let decision = decide(&host);
        // Severity bands, and within a band the order the policy evaluated the
        // rules in (a stable sort keeps it): reaper before reap before the
        // nightly alert, and the two informational flags last in the order rule
        // 2 then rule 4 produced them.
        assert_eq!(
            kinds(&decision),
            vec![
                "alert_operator",
                "reap_scratch",
                "reap_exact_pids",
                "nightly_failing",
                "flag_tmpfs_builds",
                "keep_zoder_pin"
            ]
        );
        assert_eq!(decide(&host), decision, "the ordering is deterministic");
    }

    #[test]
    fn the_thresholds_are_the_policy_constants() {
        assert_eq!(DISK_REAPER_PCT, 70.0);
        assert_eq!(DISK_NO_BUILDS_PCT, 85.0);
        assert_eq!(REAPER_RETENTION_DAYS, 3);
        assert_eq!(ZODER_NIGHTLY_ALERT_DAYS, 2);
        assert!(Severity::Critical > Severity::Warn);
        assert!(Severity::Warn > Severity::Info);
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

    /// The report IS the payload: at step 1 the engine hands the decision the
    /// trigger event verbatim, so a well-formed trigger has no `report` wrapper
    /// to unwrap. This is the shape the SOP's step-1 input contract declares.
    #[test]
    fn capability_decides_from_a_piped_report() {
        let input = json!({
            "input": {
                "host": "host_b",
                "disk_used_fraction": 0.71
            }
        });
        let out = FleetHygieneDecideCapability.execute(ctx(), input).unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["host"], "host_b");
        assert_eq!(out.output["actions"][0]["action"], "reap_scratch");
        assert_eq!(out.output["requires_approval"], true);
    }

    #[test]
    fn capability_fails_closed_on_a_malformed_report() {
        let out = FleetHygieneDecideCapability
            .execute(ctx(), json!({}))
            .unwrap();
        assert!(!out.success);
        assert!(
            out.error.unwrap().contains("no report"),
            "an empty step input must say there is no report to read"
        );

        let out = FleetHygieneDecideCapability
            .execute(ctx(), json!({"input": {"host": 3}}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("malformed"));

        let out = FleetHygieneDecideCapability
            .execute(
                ctx(),
                json!({"host": "a", "disk_used_fraction": 0.1, "input": {"host": "a"}}),
            )
            .unwrap();
        assert!(!out.success);
        assert!(
            out.error.unwrap().contains("exactly one"),
            "an authored plane and a payload together are refused"
        );
    }

    #[test]
    fn capability_output_satisfies_its_declared_schema() {
        let mut host = report();
        host.disk_used_fraction = 0.95;
        host.leaked = vec![leak(5)];
        let output = serde_json::to_value(decide(&host)).unwrap();
        let schema = FleetHygieneDecideCapability
            .describe()
            .output_schema
            .unwrap();
        crate::sop::schema::validate_value(&schema, &output)
            .expect("the decision must satisfy the declared schema");

        // The empty case is built explicitly rather than borrowed from
        // `report()`'s defaults: a later change to those defaults would
        // silently turn this into a second populated case and the assertion
        // would stop testing what it says it tests.
        let quiet = HostReport {
            disk_used_fraction: 0.0,
            ..report()
        };
        let no_actions = decide(&quiet);
        assert!(
            no_actions.actions.is_empty(),
            "the fixture must really produce an empty action list: {no_actions:?}"
        );
        let empty = serde_json::to_value(&no_actions).unwrap();
        crate::sop::schema::validate_value(&schema, &empty)
            .expect("an empty action list must satisfy the declared schema");
    }
}
