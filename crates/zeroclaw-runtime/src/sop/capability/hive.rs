//! `hive.job_create` and `hive.job_status` deterministic SOP capabilities.
//!
//! Job intake is the one place where a SOP's decision turns into fleet work, so
//! the two capabilities here are deliberately narrow:
//!
//! - **`hive.job_create`** POSTs one job to the Hive bus (`<bus>/v1/jobs`)
//!   carrying the bus's own `JobCreate` fields, with `X-Hive-Actor` naming the
//!   submitter. It returns the job id and the echoes a downstream step needs.
//! - **`hive.job_status`** reads one job back through the bus's LIST route
//!   (`<bus>/v1/jobs?limit=N`) and selects the requested id, reporting the
//!   status plus the completion-evidence fields the completion gate reads
//!   (`head_sha`, `remote_verified`, `commits`, `exit_code`, `worktree_clean`).
//!   The bus also exposes a per-id GET, but the list route is the read path
//!   every other client uses, so a capability built on it cannot drift onto a
//!   route nobody else exercises.
//!
//! ## Why the bus address is configuration, never an input
//!
//! Both capabilities reach the bus through an injected [`HttpHiveBusAdapter`]
//! built from `[sop.hive] bus_url`. A step's input can never name the bus: a
//! payload that could redirect a fleet-visible write to another host would make
//! an event payload, not the operator's config, the authority for where work
//! lands. The same split applies field by field — the STATIC authored `with`
//! plane owns the routing fields (`kind`, `project`, `repo`, `base_branch`,
//! `eligible_kinds`, `eligible_hosts`, `preferred_models`) and the piped run
//! payload may supply only the per-job fields (`submitter_urn`, `head_branch`,
//! `description`), which is why `requires_authored_input()` is `true`. A payload
//! that carries a routing field at all is rejected rather than ignored.
//!
//! ## Fail-closed
//!
//! Like `forge.comment` / `llm.generate`, both capabilities hold an optional
//! adapter and report a clear failure when it is `None` (CLI / offline paths, or
//! a daemon whose config names no bus). They also fail closed on an unreadable
//! answer: a non-2xx status, a body that is not the documented JSON shape, or a
//! job id the listing does not contain are failures, never a default value.
//!
//! ## Secrets
//!
//! A bearer credential reference is resolved for every call and sent only as an
//! Authorization header. `X-Hive-Actor` carries a submitter URN (an identity,
//! not a secret). Errors name status codes but never echo credential, request or
//! response bodies into a step output.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// Bus `limit` bounds. The bus itself clamps to `max_limit=1000`; the
/// capability refuses a value it cannot honor instead of silently reading a
/// different window than the step asked for.
const MIN_LIST_LIMIT: u32 = 1;
const MAX_LIST_LIMIT: u32 = 1000;
const DEFAULT_LIST_LIMIT: u32 = 100;

/// The job fields a `hive.job_create` step submits, mirroring the bus's
/// `JobCreate` schema. Optional fields are omitted from the request body when
/// unset rather than sent as `null`: on `base_branch` / `head_branch` the bus
/// distinguishes "unset" from an explicit value, because a job may be asked to
/// clone a branch that does not exist upstream yet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HiveJobRequest {
    /// Who is asking. Also sent as the `X-Hive-Actor` header.
    pub submitter_urn: String,
    /// Work type (`code-edit`, `review`, `build`, ...).
    pub kind: String,
    /// Project tag the bus routes and filters on.
    pub project: String,
    /// `owner/name` on the configured git site.
    pub repo: String,
    /// Branch (or PR head) the worker checks out.
    pub head_branch: String,
    /// Optional upstream branch the worker clones `head_branch` from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Restrict to agent kinds. Absent = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_kinds: Option<Vec<String>>,
    /// Restrict to worker hosts. Absent = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_hosts: Option<Vec<String>>,
    /// Ranked model preference. Absent = the worker's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_models: Option<Vec<String>>,
    /// Free-text job description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The completion evidence a `hive.job_status` step reports. Every evidence
/// field is optional because a queued or running job has no result yet;
/// `status` is the only field a job row always carries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveJobStatus {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_clean: Option<bool>,
}

/// Injected seam that performs the actual bus calls. Kept **synchronous**
/// because [`SopCapability::execute`] is sync (called under the engine mutex);
/// [`HttpHiveBusAdapter`] bridges to async `reqwest` on its own thread.
pub trait HiveBusAdapter: Send + Sync {
    /// Submit one job. Returns the bus's job id.
    fn create_job(&self, request: &HiveJobRequest) -> std::result::Result<String, String>;

    /// Read one job by id through the bus's list route. Fails when the listing
    /// does not contain the id (the window was too small, or the id is wrong).
    fn job_status(&self, job_id: &str, limit: u32) -> std::result::Result<HiveJobStatus, String>;
}

/// Routing fields a step authors statically. A piped payload may set none of
/// them; naming one in the payload is a fail-closed authoring error, not a
/// value to ignore, because it means the step's static plane disagrees with the
/// event it was handed.
const ROUTING_FIELDS: &[&str] = &[
    "kind",
    "project",
    "repo",
    "base_branch",
    "eligible_kinds",
    "eligible_hosts",
    "preferred_models",
];

/// Read one field from the authored plane only.
fn authored_string(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Read one authored routing field as a string list. Rejects a non-array or a
/// non-string entry rather than dropping it: a half-parsed `eligible_hosts` is a
/// different job from the authored one, and the SOP would never learn.
fn authored_string_list(
    input: &Value,
    key: &str,
) -> std::result::Result<Option<Vec<String>>, String> {
    let Some(value) = input.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let array = value
        .as_array()
        .ok_or_else(|| format!("hive: authored '{key}' must be an array of strings"))?;
    array
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    format!("hive: authored '{key}' must contain only non-empty strings")
                })
        })
        .collect::<std::result::Result<Vec<String>, String>>()
        .map(Some)
}

/// Read one per-job field: the piped payload wins, then the authored plane.
/// The piped value arrives under `input` (the registry's authored-input
/// contract) and is data, never configuration.
fn dynamic_string(input: &Value, key: &str) -> Option<String> {
    input
        .get("input")
        .filter(|piped| piped.is_object())
        .and_then(|piped| piped.get(key))
        .or_else(|| input.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Fail closed when a payload carries a routing field: the step's static plane
/// is the authority for where work runs, and a payload that also names one is
/// reporting a disagreement the operator must see, not a value to drop.
fn reject_routing_fields_in_payload(input: &Value) -> std::result::Result<(), String> {
    let Some(piped) = input.get("input").filter(|value| value.is_object()) else {
        return Ok(());
    };
    let Some(object) = piped.as_object() else {
        return Ok(());
    };
    match ROUTING_FIELDS.iter().find(|key| object.contains_key(**key)) {
        Some(key) => Err(format!(
            "hive.job_create: the run payload sets '{key}', which only the step's authored \
             `with` configuration may set"
        )),
        None => Ok(()),
    }
}

/// Build the submit body from a capability step's input, failing closed with a
/// field-precise error rather than posting a partial job.
fn resolve_job_request(input: &Value) -> std::result::Result<HiveJobRequest, String> {
    reject_routing_fields_in_payload(input)?;
    // A routing field that is present but not a usable string would otherwise be
    // silently dropped, turning an authored `kind = 7` into an unkinded job.
    for key in ["kind", "project", "repo", "base_branch"] {
        if input.get(key).is_some_and(|value| !value.is_null())
            && authored_string(input, key).is_none()
        {
            return Err(format!(
                "hive.job_create: authored '{key}' must be a non-empty string"
            ));
        }
    }
    let required = |key: &str| {
        authored_string(input, key).ok_or_else(|| {
            format!("hive.job_create: missing authored '{key}' in the step's `with` configuration")
        })
    };
    Ok(HiveJobRequest {
        submitter_urn: dynamic_string(input, "submitter_urn").ok_or_else(|| {
            "hive.job_create: missing 'submitter_urn' — set it in the step's authored `with` \
             configuration or pass it in the run payload"
                .to_string()
        })?,
        kind: required("kind")?,
        project: required("project")?,
        repo: required("repo")?,
        head_branch: dynamic_string(input, "head_branch")
            .ok_or_else(|| "hive.job_create: missing 'head_branch'".to_string())?,
        base_branch: authored_string(input, "base_branch"),
        eligible_kinds: authored_string_list(input, "eligible_kinds")?,
        eligible_hosts: authored_string_list(input, "eligible_hosts")?,
        preferred_models: authored_string_list(input, "preferred_models")?,
        description: dynamic_string(input, "description"),
    })
}

/// `hive.job_create` capability. Holds an optional adapter; `None` = fail-closed.
pub struct HiveJobCreateCapability {
    adapter: Option<Arc<dyn HiveBusAdapter>>,
}

impl HiveJobCreateCapability {
    pub fn new(adapter: Option<Arc<dyn HiveBusAdapter>>) -> Self {
        Self { adapter }
    }
}

impl SopCapability for HiveJobCreateCapability {
    fn id(&self) -> &'static str {
        "hive.job_create"
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Submit one job to the Hive bus (fail-closed until a bus adapter is injected)",
            // Deterministic in the SOP-engine sense: a fixed pipeline step with a
            // replayable position. Not idempotent: each call creates one job.
            deterministic: true,
            idempotent: false,
            reversible: false,
            // Retry is not supported on purpose: a retried create is a second job.
            // A step that wants retry semantics must gate before it submits.
            supports_retry: false,
            required_permissions: vec!["hive.job.submit"],
            input_schema: Some(json!({
                "type": "object",
                "required": ["kind", "project", "repo"],
                "properties": {
                    "kind": { "type": "string", "description": "bus JobCreate kind (authored only)" },
                    "project": { "type": "string", "description": "project tag (authored only)" },
                    "repo": { "type": "string", "description": "owner/name (authored only)" },
                    "base_branch": { "type": "string", "description": "upstream base branch (authored only)" },
                    "eligible_kinds": { "type": "array", "items": { "type": "string" }, "description": "authored only" },
                    "eligible_hosts": { "type": "array", "items": { "type": "string" }, "description": "authored only" },
                    "preferred_models": { "type": "array", "items": { "type": "string" }, "description": "authored only" },
                    "submitter_urn": { "type": "string", "description": "submitter identity; authored or piped" },
                    "head_branch": { "type": "string", "description": "branch to build; authored or piped" },
                    "description": { "type": "string", "description": "job description; authored or piped" },
                    "input": { "description": "the piped run payload (untrusted; may supply only submitter_urn, head_branch, description)" }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["job_id", "kind"],
                "properties": {
                    "job_id": { "type": "string", "description": "the bus's job id" },
                    "kind": { "type": "string", "description": "echo of the submitted kind" },
                    "repo": { "type": "string", "description": "echo of the submitted repo" },
                    "head_branch": { "type": "string", "description": "echo of the submitted head branch" },
                    "submitter_urn": { "type": "string", "description": "echo of the submitting identity" }
                }
            })),
        }
    }

    /// The routing fields are authored configuration, so a step must carry a
    /// static `with` block; a payload-only step fails closed at registry
    /// validation instead of letting a trigger choose where work runs.
    fn requires_authored_input(&self) -> bool {
        true
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let Some(adapter) = self.adapter.as_ref() else {
            return Ok(CapabilityResult::failure(
                "hive.job_create capability requires an injected Hive-bus adapter \
                 (set [sop.hive] bus_url and run on the daemon)",
            ));
        };
        let request = match resolve_job_request(&input) {
            Ok(request) => request,
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        match adapter.create_job(&request) {
            Ok(job_id) => {
                let mut output = json!({
                "job_id": job_id,
                "kind": request.kind,
                "repo": request.repo,
                "head_branch": request.head_branch,
                "submitter_urn": request.submitter_urn,
                });
                // Preserve an exact decision audit through dispatch. This is data,
                // never a routing or authorization field.
                if let Some(content) = input.get("input").and_then(|p| p.get("content")) {
                    output["content"] = content.clone();
                }
                Ok(CapabilityResult::success(output))
            }
            Err(error) => Ok(CapabilityResult::failure(format!(
                "hive.job_create: bus rejected the job for {}#{}: {error}",
                request.repo, request.head_branch
            ))),
        }
    }
}

/// `hive.job_status` capability. Holds an optional adapter; `None` = fail-closed.
pub struct HiveJobStatusCapability {
    adapter: Option<Arc<dyn HiveBusAdapter>>,
}

impl HiveJobStatusCapability {
    pub fn new(adapter: Option<Arc<dyn HiveBusAdapter>>) -> Self {
        Self { adapter }
    }
}

impl SopCapability for HiveJobStatusCapability {
    fn id(&self) -> &'static str {
        "hive.job_status"
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Read one Hive job's status and completion evidence (fail-closed until a bus adapter is injected)",
            deterministic: true,
            idempotent: true,
            reversible: true,
            supports_retry: true,
            required_permissions: vec!["hive.job.read"],
            input_schema: Some(json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": { "type": "string", "description": "the bus job id to select" },
                    "limit": { "type": "integer", "description": "list window size (1..=1000, default 100)" },
                    "input": { "description": "the piped run payload carrying job_id from a prior hive.job_create step" }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["job_id", "status"],
                "properties": {
                    "job_id": { "type": "string" },
                    "status": { "type": "string" },
                    "head_sha": { "type": "string" },
                    "remote_verified": { "type": "boolean" },
                    "commits": { "type": "array", "items": { "type": "string" } },
                    "exit_code": { "type": "integer" },
                    "worktree_clean": { "type": "boolean" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let Some(adapter) = self.adapter.as_ref() else {
            return Ok(CapabilityResult::failure(
                "hive.job_status capability requires an injected Hive-bus adapter \
                 (set [sop.hive] bus_url and run on the daemon)",
            ));
        };
        let Some(job_id) = dynamic_string(&input, "job_id") else {
            return Ok(CapabilityResult::failure(
                "hive.job_status: missing 'job_id' — pipe the output of hive.job_create or set \
                 the field in the step's `with`",
            ));
        };
        let limit = match input.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIST_LIMIT,
            Some(_) => {
                let parsed = input
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| (MIN_LIST_LIMIT..=MAX_LIST_LIMIT).contains(value));
                match parsed {
                    Some(limit) => limit,
                    None => {
                        return Ok(CapabilityResult::failure(format!(
                            "hive.job_status: authored 'limit' must be an integer in \
                             {MIN_LIST_LIMIT}..={MAX_LIST_LIMIT}"
                        )));
                    }
                }
            }
        };
        match adapter.job_status(&job_id, limit) {
            Ok(status) => {
                let mut object = serde_json::Map::new();
                object.insert("job_id".to_string(), Value::String(job_id));
                object.insert("status".to_string(), Value::String(status.status));
                if let Some(head_sha) = status.head_sha {
                    object.insert("head_sha".to_string(), Value::String(head_sha));
                }
                if let Some(remote_verified) = status.remote_verified {
                    object.insert("remote_verified".to_string(), Value::Bool(remote_verified));
                }
                if let Some(commits) = status.commits {
                    object.insert(
                        "commits".to_string(),
                        Value::Array(commits.into_iter().map(Value::String).collect()),
                    );
                }
                if let Some(exit_code) = status.exit_code {
                    object.insert("exit_code".to_string(), Value::from(exit_code));
                }
                if let Some(worktree_clean) = status.worktree_clean {
                    object.insert("worktree_clean".to_string(), Value::Bool(worktree_clean));
                }
                Ok(CapabilityResult::success(Value::Object(object)))
            }
            Err(error) => Ok(CapabilityResult::failure(format!(
                "hive.job_status: could not read job {job_id}: {error}"
            ))),
        }
    }
}

/// [`HiveBusAdapter`] over the configured Hive bus HTTP endpoint.
///
/// The bus address comes from `[sop.hive] bus_url`; the client is built without
/// proxy discovery and without redirects, so an environment proxy or a 30x from
/// an intermediary cannot silently re-point a fleet write.
#[derive(Debug)]
pub struct HttpHiveBusAdapter {
    bus: String,
    actor_urn: Option<String>,
    client: reqwest::Client,
    request_timeout: Duration,
    credential: Option<super::credential::BearerCredentialRef>,
}

impl HttpHiveBusAdapter {
    pub fn new_with_credential(
        bus: &str,
        request_timeout: Duration,
        credential: super::credential::BearerCredentialRef,
        actor_urn: &str,
    ) -> std::result::Result<Self, String> {
        if actor_urn.trim().is_empty() {
            return Err("hive actor_urn is missing; set [sop.hive] actor_urn".into());
        }
        let mut adapter = Self::new(bus, request_timeout)?;
        adapter.credential = Some(credential);
        adapter.actor_urn = Some(actor_urn.to_owned());
        Ok(adapter)
    }

    /// Build an adapter for `bus` — the configured base URL, already trimmed of
    /// any trailing slash by the config accessor.
    pub fn new(bus: &str, request_timeout: Duration) -> std::result::Result<Self, String> {
        let bus = bus.trim().trim_end_matches('/').to_string();
        if bus.is_empty() {
            return Err("hive bus url is empty; set [sop.hive] bus_url".to_string());
        }
        if request_timeout.is_zero() {
            return Err("hive request timeout must be greater than zero".to_string());
        }
        let parsed =
            reqwest::Url::parse(&bus).map_err(|_| "hive bus URL is invalid".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("hive bus URL must not embed credentials, query or fragment".into());
        }

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(request_timeout)
            .build()
            .map_err(|error| format!("hive bus http client could not be built: {error}"))?;
        Ok(Self {
            bus,
            actor_urn: None,
            client,
            request_timeout,
            credential: None,
        })
    }

    fn url(&self) -> String {
        format!("{}/v1/jobs", self.bus)
    }

    /// Parse the bus's `POST /v1/jobs` answer. The bus answers
    /// `{"id": ..., "created_at": ..., "coalesced": bool}`; anything else is a
    /// malformed body and fails closed rather than returning an empty id.
    fn parse_created(body: &str) -> std::result::Result<String, String> {
        let value: Value = serde_json::from_str(body)
            .map_err(|error| format!("bus response was not JSON: {error}"))?;
        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "bus response carried no job id".to_string())
    }

    /// Parse the bus's `GET /v1/jobs` answer and select `job_id`. The listing
    /// is `{"count": N, "total": T, "jobs": [ ... ]}`.
    fn parse_status(body: &str, job_id: &str) -> std::result::Result<HiveJobStatus, String> {
        let value: Value = serde_json::from_str(body)
            .map_err(|error| format!("bus listing was not JSON: {error}"))?;
        let jobs = value
            .get("jobs")
            .and_then(Value::as_array)
            .ok_or_else(|| "bus listing carried no 'jobs' array".to_string())?;
        let job = jobs
            .iter()
            .find(|job| job.get("id").and_then(Value::as_str) == Some(job_id))
            .ok_or_else(|| format!("job {job_id} is not in the requested listing window"))?;
        let status = job
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|status| !status.is_empty())
            .ok_or_else(|| format!("job {job_id} carried no status"))?
            .to_string();
        // The completion evidence lives under `result`; a row that carries it at
        // the top level is still read, so the capability does not depend on one
        // lineage's column layout.
        let evidence = |key: &str| -> Option<&Value> {
            job.get("result")
                .filter(|result| result.is_object())
                .and_then(|result| result.get(key))
                .or_else(|| job.get(key))
        };
        Ok(HiveJobStatus {
            status,
            head_sha: evidence("head_sha")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|sha| !sha.is_empty())
                .map(str::to_string),
            remote_verified: evidence("remote_verified").and_then(Value::as_bool),
            commits: evidence("commits").and_then(|value| {
                value.as_array().map(|array| {
                    array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
            }),
            exit_code: evidence("exit_code").and_then(Value::as_i64),
            worktree_clean: evidence("worktree_clean").and_then(Value::as_bool),
        })
    }
}

/// Read a bus response body, mapping a non-2xx status to a message that names
/// the status code but never echoes the body (it may carry request content).
async fn read_ok(response: reqwest::Response, what: &str) -> std::result::Result<String, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("{what} returned HTTP {}", status.as_u16()));
    }
    response
        .text()
        .await
        .map_err(|error| format!("{what} response body could not be read: {error}"))
}

/// Name a transport failure in the terms the SOP's `on_failure` policy can act
/// on. A client-side deadline and the bridge deadline race by design — both are
/// the same budget — so both must read as "timed out" rather than one of them
/// surfacing as an opaque transport error.
fn transport_error(what: &str, budget: Duration, error: reqwest::Error) -> String {
    if error.is_timeout() {
        format!("{what} timed out after {}s", budget.as_secs_f64())
    } else if error.is_connect() {
        format!("{what} could not connect to the bus")
    } else {
        format!("{what} failed at transport")
    }
}

impl HiveBusAdapter for HttpHiveBusAdapter {
    fn create_job(&self, request: &HiveJobRequest) -> std::result::Result<String, String> {
        let client = self.client.clone();
        let url = self.url();
        let timeout = self.request_timeout;
        let body = serde_json::to_vec(request)
            .map_err(|error| format!("hive job request could not be encoded: {error}"))?;
        let actor = request.submitter_urn.clone();
        let token = self
            .credential
            .as_ref()
            .ok_or("hive bearer credential reference missing")?
            .resolve()?;
        // `run_bridged_to_completion`, not the plain timeout bridge: a job that
        // was created while the caller gave up would leave the fleet running work
        // the SOP believes it never dispatched, and a retried create would be a
        // second job. Wait for the bus's real answer instead.
        super::bridge::run_bridged_to_completion(
            async move {
                let response = client
                    .post(&url)
                    .header("X-Hive-Actor", &actor)
                    .bearer_auth(&token)
                    .header("Content-Type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(|error| transport_error("hive bus job create", timeout, error))?;
                Self::parse_created(&read_ok(response, "hive bus job create").await?)
            },
            timeout,
            "hive job create",
        )
    }

    fn job_status(&self, job_id: &str, limit: u32) -> std::result::Result<HiveJobStatus, String> {
        let client = self.client.clone();
        let url = self.url();
        let job_id = job_id.to_string();
        let timeout = self.request_timeout;
        let actor = self
            .actor_urn
            .as_ref()
            .ok_or("hive actor_urn is missing")?
            .clone();
        let token = self
            .credential
            .as_ref()
            .ok_or("hive bearer credential reference missing")?
            .resolve()?;
        super::bridge::run_bridged_anyhow(
            async move {
                let response = client
                    .get(&url)
                    .header("X-Hive-Actor", &actor)
                    .bearer_auth(&token)
                    .query(&[("limit", limit.to_string())])
                    .send()
                    .await
                    .map_err(|error| {
                        anyhow::Error::msg(transport_error("hive bus job list", timeout, error))
                    })?;
                let body = read_ok(response, "hive bus job list")
                    .await
                    .map_err(anyhow::Error::msg)?;
                Self::parse_status(&body, &job_id).map_err(anyhow::Error::msg)
            },
            timeout,
            "hive job status",
        )
        .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct RecordingBus {
        creates: Mutex<Vec<HiveJobRequest>>,
        create_result: Mutex<Option<std::result::Result<String, String>>>,
        status_result: Mutex<Option<std::result::Result<HiveJobStatus, String>>>,
        status_calls: AtomicUsize,
        last_limit: Mutex<Option<u32>>,
    }

    impl RecordingBus {
        /// A bus whose create succeeds with `job-1` and whose read reports a
        /// done job with no recorded evidence.
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                create_result: Mutex::new(Some(Ok("job-1".into()))),
                status_result: Mutex::new(Some(Ok(HiveJobStatus {
                    status: "done".into(),
                    ..HiveJobStatus::default()
                }))),
                ..Self::default()
            })
        }
    }

    impl HiveBusAdapter for RecordingBus {
        fn create_job(&self, request: &HiveJobRequest) -> std::result::Result<String, String> {
            self.creates.lock().unwrap().push(request.clone());
            self.create_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Err("no scripted create result".into()))
        }

        fn job_status(
            &self,
            _job_id: &str,
            limit: u32,
        ) -> std::result::Result<HiveJobStatus, String> {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_limit.lock().unwrap() = Some(limit);
            self.status_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Err("no scripted status result".into()))
        }
    }

    #[test]
    fn credential_reference_fails_closed_and_redacts() {
        let canary = "CANARY_DOCTOR_TOKEN_2468";
        let path = std::env::temp_dir().join(format!("doctor-credential-{}", std::process::id()));
        std::fs::write(&path, canary).unwrap();
        // The loader requires an owner-only file; do not depend on the process umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let credential = super::super::credential::BearerCredentialRef::File(path.clone());
        assert!(!format!("{credential:?}").contains(canary));
        assert_eq!(credential.resolve().unwrap(), canary);
        assert!(!format!("{credential:?}").contains(path.to_str().unwrap()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(credential.resolve().is_err());
        }
        std::fs::remove_file(&path).unwrap();
        let error = credential.resolve().unwrap_err();
        assert!(!error.contains(canary));
        assert!(error.contains("credential file"));
    }

    fn ctx() -> CapabilityContext {
        CapabilityContext {
            run_id: "r1".into(),
            sop_name: "s".into(),
            step_number: 1,
            sop_location: None,
        }
    }

    fn authored() -> Value {
        json!({
            "kind": "code-edit",
            "project": "riskyeats",
            "repo": "acme/riskyeats",
            "base_branch": "main",
            "eligible_hosts": ["host_b"],
            "preferred_models": ["MiniMax-M3.1-Flash-Preview"],
            "input": {"submitter_urn": "urn:hive:claude-code:jason", "head_branch": "feat/x"}
        })
    }

    // ── hive.job_create ───────────────────────────────────────────

    #[test]
    fn create_fails_closed_without_adapter() {
        let out = HiveJobCreateCapability::new(None)
            .execute(ctx(), authored())
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("[sop.hive] bus_url"));
    }

    #[test]
    fn create_submits_the_documented_fields_and_returns_the_job_id() {
        let bus = RecordingBus::ok();
        let out = HiveJobCreateCapability::new(Some(bus.clone()))
            .execute(ctx(), authored())
            .unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["job_id"], "job-1");
        let created = bus.creates.lock().unwrap();
        assert_eq!(created.len(), 1);
        let request = &created[0];
        assert_eq!(request.kind, "code-edit");
        assert_eq!(request.project, "riskyeats");
        assert_eq!(request.repo, "acme/riskyeats");
        assert_eq!(request.head_branch, "feat/x");
        assert_eq!(request.base_branch.as_deref(), Some("main"));
        assert_eq!(request.submitter_urn, "urn:hive:claude-code:jason");
        assert_eq!(
            request.eligible_hosts,
            Some(vec!["host_b".to_string()]),
            "eligible_hosts must reach the bus verbatim"
        );
        assert_eq!(
            request.preferred_models,
            Some(vec!["MiniMax-M3.1-Flash-Preview".to_string()])
        );
        assert_eq!(request.eligible_kinds, None);
    }

    #[test]
    fn create_refuses_routing_fields_from_the_piped_payload() {
        for key in ["eligible_hosts", "kind", "repo", "base_branch"] {
            let bus = RecordingBus::ok();
            let mut input = authored();
            let piped = input.get_mut("input").unwrap().as_object_mut().unwrap();
            piped.insert(key.to_string(), json!(["every-host-on-the-fleet"]));
            let out = HiveJobCreateCapability::new(Some(bus.clone()))
                .execute(ctx(), input)
                .unwrap();
            assert!(!out.success, "a payload must not set {key}: {out:?}");
            assert!(out.error.unwrap().contains(key));
            assert!(
                bus.creates.lock().unwrap().is_empty(),
                "a payload routing field must fail before any bus call"
            );
        }
    }

    #[test]
    fn create_fails_closed_on_missing_authored_routing_fields() {
        let bus = RecordingBus::ok();
        for missing in ["kind", "project", "repo"] {
            let mut input = authored();
            input.as_object_mut().unwrap().remove(missing);
            let out = HiveJobCreateCapability::new(Some(bus.clone()))
                .execute(ctx(), input)
                .unwrap();
            assert!(!out.success, "missing {missing} must fail");
            assert!(out.error.unwrap().contains(missing));
        }
        assert!(bus.creates.lock().unwrap().is_empty());
    }

    #[test]
    fn create_fails_closed_on_an_unusable_authored_routing_field() {
        let bus = RecordingBus::ok();
        let mut input = authored();
        input
            .as_object_mut()
            .unwrap()
            .insert("kind".into(), json!(7));
        let out = HiveJobCreateCapability::new(Some(bus.clone()))
            .execute(ctx(), input)
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("kind"));
        assert!(bus.creates.lock().unwrap().is_empty());
    }

    #[test]
    fn create_rejects_a_malformed_eligibility_list_before_posting() {
        for bad in [json!("host_b"), json!([1, 2]), json!([""])] {
            let bus = RecordingBus::ok();
            let mut input = authored();
            input
                .as_object_mut()
                .unwrap()
                .insert("eligible_hosts".into(), bad.clone());
            let out = HiveJobCreateCapability::new(Some(bus.clone()))
                .execute(ctx(), input)
                .unwrap();
            assert!(!out.success, "eligible_hosts {bad} must fail");
            assert!(out.error.unwrap().contains("eligible_hosts"));
            assert!(bus.creates.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn create_requires_a_submitter_identity_and_a_head_branch() {
        let bus = RecordingBus::ok();
        let mut no_urn = authored();
        no_urn.as_object_mut().unwrap().remove("input");
        let out = HiveJobCreateCapability::new(Some(bus.clone()))
            .execute(ctx(), no_urn)
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("submitter_urn"));

        let mut no_branch = authored();
        no_branch
            .as_object_mut()
            .unwrap()
            .get_mut("input")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("head_branch");
        let out = HiveJobCreateCapability::new(Some(bus.clone()))
            .execute(ctx(), no_branch)
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("head_branch"));
        assert!(bus.creates.lock().unwrap().is_empty());
    }

    #[test]
    fn create_maps_a_bus_rejection_to_a_capability_failure_naming_the_job() {
        let bus = Arc::new(RecordingBus {
            create_result: Mutex::new(Some(Err("bus returned HTTP 422".into()))),
            ..RecordingBus::default()
        });
        let out = HiveJobCreateCapability::new(Some(bus))
            .execute(ctx(), authored())
            .unwrap();
        assert!(!out.success);
        let error = out.error.unwrap();
        assert!(error.contains("bus returned HTTP 422"));
        assert!(error.contains("acme/riskyeats#feat/x"));
    }

    // ── hive.job_status ───────────────────────────────────────────

    #[test]
    fn status_fails_closed_without_adapter() {
        let out = HiveJobStatusCapability::new(None)
            .execute(ctx(), json!({"job_id": "job-1"}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("[sop.hive] bus_url"));
    }

    #[test]
    fn status_reads_the_piped_job_id_and_reports_completion_evidence() {
        let bus = Arc::new(RecordingBus {
            status_result: Mutex::new(Some(Ok(HiveJobStatus {
                status: "done".into(),
                head_sha: Some("abc123".into()),
                remote_verified: Some(true),
                commits: Some(vec!["abc123".into()]),
                exit_code: Some(0),
                worktree_clean: Some(true),
            }))),
            ..RecordingBus::default()
        });
        let out = HiveJobStatusCapability::new(Some(bus))
            .execute(ctx(), json!({"input": {"job_id": "job-9"}}))
            .unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["job_id"], "job-9");
        assert_eq!(out.output["status"], "done");
        assert_eq!(out.output["head_sha"], "abc123");
        assert_eq!(out.output["remote_verified"], true);
        assert_eq!(out.output["commits"], json!(["abc123"]));
        assert_eq!(out.output["exit_code"], 0);
        assert_eq!(out.output["worktree_clean"], true);
    }

    #[test]
    fn status_omits_evidence_fields_a_job_has_not_recorded() {
        let bus = RecordingBus::ok();
        let out = HiveJobStatusCapability::new(Some(bus.clone()))
            .execute(ctx(), json!({"job_id": "job-1"}))
            .unwrap();
        assert!(out.success);
        assert_eq!(out.output["status"], "done");
        assert!(out.output.get("head_sha").is_none());
        assert!(out.output.get("exit_code").is_none());
        assert_eq!(*bus.last_limit.lock().unwrap(), Some(100), "default limit");
    }

    #[test]
    fn status_honors_an_authored_limit_and_rejects_one_it_cannot_read() {
        let bus = RecordingBus::ok();
        let out = HiveJobStatusCapability::new(Some(bus.clone()))
            .execute(ctx(), json!({"job_id": "job-1", "limit": 250}))
            .unwrap();
        assert!(out.success);
        assert_eq!(*bus.last_limit.lock().unwrap(), Some(250));

        for bad in [json!(0), json!(1001), json!("100")] {
            let out = HiveJobStatusCapability::new(Some(bus.clone()))
                .execute(ctx(), json!({"job_id": "job-1", "limit": bad.clone()}))
                .unwrap();
            assert!(!out.success, "limit {bad} must fail");
            assert!(out.error.unwrap().contains("limit"));
        }
        assert_eq!(
            bus.status_calls.load(Ordering::SeqCst),
            1,
            "an unusable limit must fail before any bus call"
        );
    }

    #[test]
    fn status_requires_a_job_id() {
        let bus = RecordingBus::ok();
        let out = HiveJobStatusCapability::new(Some(bus.clone()))
            .execute(ctx(), json!({"limit": 10}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("job_id"));
        assert_eq!(bus.status_calls.load(Ordering::SeqCst), 0);
    }

    // ── HTTP adapter against a local mock bus ─────────────────────

    /// A local mock bus on a loopback ephemeral port. Every test binds its own
    /// port, so no test can reach the real bus or another test's server. The
    /// per-scenario routers hang under a path segment so an adapter can be
    /// pointed at one scenario without a second bus.
    fn mock_bus() -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Json, Router, http::StatusCode, routing::get};
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let jobs = |headers: axum::http::HeaderMap| async move {
            assert_eq!(
                headers.get("authorization").unwrap(),
                "Bearer CANARY_DOCTOR_TOKEN_2468"
            );
            assert_eq!(
                headers.get("x-hive-actor").unwrap(),
                "urn:operator:doctor-test"
            );
            Json(json!({
                "count": 1,
                "total": 1,
                "jobs": [{
                    "id": "job-1",
                    "status": "done",
                    "result": {
                        "head_sha": "deadbeef",
                        "remote_verified": true,
                        "commits": ["deadbeef"],
                        "exit_code": 0,
                        "worktree_clean": true
                    }
                }]
            }))
        };
        let app = Router::new()
            .route(
                "/v1/jobs",
                get(jobs).post(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").unwrap(),
                        "Bearer CANARY_DOCTOR_TOKEN_2468"
                    );
                    (
                        StatusCode::CREATED,
                        Json(json!({"id": "job-77", "created_at": 1.0, "coalesced": false})),
                    )
                }),
            )
            .route(
                "/boom/v1/jobs",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "server exploded") }),
            )
            .route(
                "/broken/v1/jobs",
                get(|| async { (StatusCode::OK, "not json at all") }),
            )
            .route(
                "/nowindow/v1/jobs",
                get(|| async { (StatusCode::OK, Json(json!({"count": 0, "jobs": []}))) }),
            )
            .route(
                "/slow/v1/jobs",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    (StatusCode::OK, Json(json!({})))
                }),
            );

        let server = zeroclaw_spawn::spawn!(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .await
                .expect("mock hive bus serve");
        });
        (format!("http://{address}"), server)
    }

    fn http_adapter(bus_root: &str, timeout: Duration) -> Arc<HttpHiveBusAdapter> {
        Arc::new(
            HttpHiveBusAdapter::new_with_credential(
                bus_root,
                timeout,
                super::super::credential::BearerCredentialRef::TestToken(
                    "CANARY_DOCTOR_TOKEN_2468".into(),
                ),
                "urn:operator:doctor-test",
            )
            .unwrap(),
        )
    }

    /// The capability call is synchronous and blocks a worker thread, so each
    /// test runs it on a blocking thread while the mock bus is served by the
    /// multi-threaded test runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_create_posts_to_the_jobs_route() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&base, Duration::from_secs(5));
        let request = HiveJobRequest {
            submitter_urn: "urn:hive:claude-code:jason".into(),
            kind: "code-edit".into(),
            project: "riskyeats".into(),
            repo: "acme/riskyeats".into(),
            head_branch: "feat/x".into(),
            base_branch: Some("main".into()),
            eligible_hosts: Some(vec!["host_b".into()]),
            preferred_models: None,
            eligible_kinds: None,
            description: Some("do the thing".into()),
        };
        let job_id = tokio::task::spawn_blocking(move || adapter.create_job(&request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job_id, "job-77");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_status_reads_the_listing_route_and_selects_the_job() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&base, Duration::from_secs(5));
        let status = tokio::task::spawn_blocking(move || adapter.job_status("job-1", 50))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.status, "done");
        assert_eq!(status.head_sha.as_deref(), Some("deadbeef"));
        assert_eq!(status.remote_verified, Some(true));
        assert_eq!(status.commits, Some(vec!["deadbeef".to_string()]));
        assert_eq!(status.exit_code, Some(0));
        assert_eq!(status.worktree_clean, Some(true));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_status_names_the_status_code_without_echoing_the_body() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&format!("{base}/boom"), Duration::from_secs(5));
        let error = tokio::task::spawn_blocking(move || adapter.job_status("job-1", 10))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("HTTP 500"), "got {error}");
        assert!(!error.contains("server exploded"), "body leaked: {error}");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_status_fails_closed_on_a_malformed_body() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&format!("{base}/broken"), Duration::from_secs(5));
        let error = tokio::task::spawn_blocking(move || adapter.job_status("job-1", 10))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("not JSON"), "got {error}");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_status_fails_closed_when_the_job_is_outside_the_window() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&format!("{base}/nowindow"), Duration::from_secs(5));
        let error = tokio::task::spawn_blocking(move || adapter.job_status("job-9", 10))
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            error.contains("not in the requested listing window"),
            "got {error}"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_status_times_out_on_a_bus_that_never_answers() {
        let (base, server) = mock_bus();
        let adapter = http_adapter(&format!("{base}/slow"), Duration::from_millis(200));
        let started = std::time::Instant::now();
        let error = tokio::task::spawn_blocking(move || adapter.job_status("job-1", 10))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("timed out"), "got {error}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the read must fail at its own bound, not hang"
        );
        server.abort();
    }

    #[test]
    fn adapter_refuses_an_empty_bus_url_and_a_zero_timeout() {
        let error = HttpHiveBusAdapter::new("   ", Duration::from_secs(5)).unwrap_err();
        assert!(error.contains("bus_url"), "got {error}");
        let error = HttpHiveBusAdapter::new("http://bus", Duration::ZERO).unwrap_err();
        assert!(error.contains("timeout"), "got {error}");
    }

    #[test]
    fn parse_created_requires_an_id_in_the_documented_shape() {
        assert_eq!(
            HttpHiveBusAdapter::parse_created(r#"{"id":" job-7 ","coalesced":false}"#).unwrap(),
            "job-7"
        );
        assert_eq!(
            HttpHiveBusAdapter::parse_created(r#"{"ok":true}"#).unwrap_err(),
            "bus response carried no job id"
        );
        assert!(
            HttpHiveBusAdapter::parse_created("<html/>")
                .unwrap_err()
                .contains("not JSON")
        );
    }

    #[test]
    fn parse_status_reads_evidence_from_the_top_level_for_older_rows() {
        let status = HttpHiveBusAdapter::parse_status(
            r#"{"jobs":[{"id":"j1","status":"failed","exit_code":2,"result":{"error":"boom"}}]}"#,
            "j1",
        )
        .unwrap();
        assert_eq!(status.status, "failed");
        assert_eq!(status.exit_code, Some(2));
    }

    #[test]
    fn parse_status_rejects_a_listing_without_a_jobs_array() {
        let error = HttpHiveBusAdapter::parse_status(r#"{"count":0}"#, "j1").unwrap_err();
        assert!(error.contains("no 'jobs' array"), "got {error}");
    }
}
