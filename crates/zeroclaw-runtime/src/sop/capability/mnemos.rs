//! `mnemos.store` deterministic SOP capability.
//!
//! The write-back primitive for a SOP's final step: after a decision step has
//! resolved, the run records what it decided through MNEMOS so the next run (or
//! the next operator) can read the decision history instead of reconstructing it
//! from logs.
//!
//! ## Why a deterministic capability and not an agent tool
//!
//! Same reasoning as `forge.comment`: the write must be a fixed, replayable
//! pipeline step that fires only after the decision it records, with no agent
//! turn in the path and no model choosing when to write. The authorizing
//! decision is the SOP's own deterministic decision step (or the operator gate
//! in front of it), never a judgement call.
//!
//! ## Fail-closed
//!
//! Holds an optional adapter; `None` = fail-closed (CLI / offline paths, or a
//! daemon whose config names no endpoint). An HTTP error, a malformed body, or
//! a 2xx answer carrying no memory id are all failures — never a synthesized id,
//! because a step output that claims a memory id the server never issued would
//! make the recorded decision unrecoverable.
//!
//! ## Secrets
//!
//! A bearer reference is resolved for each call and sent only in Authorization.
//! Errors name status codes, never credential or request body, so recorded memory
//! content cannot leak into a log line through a failure.
//!
//! ## Shape of the request
//!
//! MNEMOS `POST /v1/memories` takes `content`, `category`, `subcategory` and a
//! free-form `metadata` object. Tags ride inside `metadata.tags` because the
//! current `MemoryCreateRequest` has no first-class `tags` field and silently
//! drops unknown keys; putting them in `metadata` keeps them stored and
//! queryable instead of lost.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::{CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability};

/// The memory a `mnemos.store` step records.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MnemosMemory {
    /// The memory body. Required and non-empty: an empty memory records nothing.
    pub content: String,
    /// MNEMOS category (`facts`, `decisions`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Free-form subcategory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subcategory: Option<String>,
    /// Tags, carried in the request's `metadata` object (see module docs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// Injected seam that performs the actual store. Synchronous because
/// [`SopCapability::execute`] is sync; [`HttpMnemosAdapter`] bridges to async
/// `reqwest` on its own thread.
pub trait MnemosAdapter: Send + Sync {
    /// Store one memory. Returns the memory id the server issued.
    fn store(&self, memory: &MnemosMemory) -> std::result::Result<String, String>;
}

/// `mnemos.store` capability. Holds an optional adapter; `None` = fail-closed.
pub struct MnemosStoreCapability {
    adapter: Option<Arc<dyn MnemosAdapter>>,
}

impl MnemosStoreCapability {
    pub fn new(adapter: Option<Arc<dyn MnemosAdapter>>) -> Self {
        Self { adapter }
    }
}

/// Read one field: the piped payload wins, then the authored plane. The content
/// of a decision record is per-run data (it names the rounds, the panels and
/// the finding dispositions), so it is read from the payload when the previous
/// step piped it there and from the authored plane otherwise.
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

fn dynamic_string_list(
    input: &Value,
    key: &str,
) -> std::result::Result<Option<Vec<String>>, String> {
    let Some(value) = input
        .get("input")
        .filter(|piped| piped.is_object())
        .and_then(|piped| piped.get(key))
        .or_else(|| input.get(key))
    else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let array = value
        .as_array()
        .ok_or_else(|| format!("mnemos.store: '{key}' must be an array of strings"))?;
    array
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("mnemos.store: '{key}' must contain only non-empty strings"))
        })
        .collect::<std::result::Result<Vec<String>, String>>()
        .map(Some)
}

impl SopCapability for MnemosStoreCapability {
    fn id(&self) -> &'static str {
        "mnemos.store"
    }

    fn describe(&self) -> CapabilityInfo {
        CapabilityInfo {
            id: self.id(),
            description: "Record one MNEMOS memory (fail-closed until a memory adapter is injected)",
            deterministic: true,
            // Not idempotent: each call creates one memory.
            idempotent: false,
            reversible: false,
            supports_retry: false,
            required_permissions: vec!["mnemos.write"],
            input_schema: Some(json!({
                "type": "object",
                "required": ["content"],
                "properties": {
                    "content": { "type": "string", "description": "the memory body; piped from the decision step or authored" },
                    "category": { "type": "string", "description": "MNEMOS category; piped or authored" },
                    "subcategory": { "type": "string", "description": "MNEMOS subcategory; piped or authored" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "tags; piped or authored" },
                    "input": { "description": "the piped run payload (a prior decision step's output)" }
                }
            })),
            output_schema: Some(json!({
                "type": "object",
                "required": ["memory_id"],
                "properties": {
                    "memory_id": { "type": "string", "description": "the memory id MNEMOS issued" },
                    "category": { "type": "string", "description": "echo of the stored category" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "echo of the stored tags" }
                }
            })),
        }
    }

    fn execute(&self, _ctx: CapabilityContext, input: Value) -> Result<CapabilityResult> {
        let Some(adapter) = self.adapter.as_ref() else {
            return Ok(CapabilityResult::failure(
                "mnemos.store capability requires an injected MNEMOS adapter \
                 (set [sop.mnemos] endpoint and run on the daemon)",
            ));
        };
        let Some(content) = dynamic_string(&input, "content") else {
            return Ok(CapabilityResult::failure(
                "mnemos.store: missing 'content' — pipe the decision step's output or set the \
                 field in the step's `with`",
            ));
        };
        let memory = match dynamic_string_list(&input, "tags") {
            Ok(tags) => MnemosMemory {
                content,
                category: dynamic_string(&input, "category"),
                subcategory: dynamic_string(&input, "subcategory"),
                tags,
            },
            Err(error) => return Ok(CapabilityResult::failure(error)),
        };
        match adapter.store(&memory) {
            Ok(memory_id) => {
                let mut object = serde_json::Map::new();
                object.insert("memory_id".to_string(), Value::String(memory_id));
                object.insert("content".to_string(), Value::String(memory.content));
                if let Some(category) = memory.category {
                    object.insert("category".to_string(), Value::String(category));
                }
                if let Some(tags) = memory.tags {
                    object.insert(
                        "tags".to_string(),
                        Value::Array(tags.into_iter().map(Value::String).collect()),
                    );
                }
                Ok(CapabilityResult::success(Value::Object(object)))
            }
            Err(error) => Ok(CapabilityResult::failure(format!(
                "mnemos.store: memory was not recorded: {error}"
            ))),
        }
    }
}

/// [`MnemosAdapter`] over the configured MNEMOS HTTP endpoint. The endpoint comes
/// from `[sop.mnemos] endpoint`; the client is built without proxy discovery and
/// without redirects so a memory write cannot be re-pointed by an environment
/// proxy or a 30x from an intermediary.
#[derive(Debug)]
pub struct HttpMnemosAdapter {
    endpoint: String,
    client: reqwest::Client,
    request_timeout: Duration,
    credential: Option<super::credential::BearerCredentialRef>,
}

impl HttpMnemosAdapter {
    pub fn new_with_credential(
        endpoint: &str,
        request_timeout: Duration,
        credential: super::credential::BearerCredentialRef,
    ) -> std::result::Result<Self, String> {
        let mut adapter = Self::new(endpoint, request_timeout)?;
        adapter.credential = Some(credential);
        Ok(adapter)
    }

    pub fn new(endpoint: &str, request_timeout: Duration) -> std::result::Result<Self, String> {
        let endpoint = endpoint.trim().trim_end_matches('/').to_string();
        if endpoint.is_empty() {
            return Err("mnemos endpoint is empty; set [sop.mnemos] endpoint".to_string());
        }
        if request_timeout.is_zero() {
            return Err("mnemos request timeout must be greater than zero".to_string());
        }
        let parsed = reqwest::Url::parse(&endpoint)
            .map_err(|_| "mnemos endpoint URL is invalid".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("mnemos endpoint URL must not embed credentials, query or fragment".into());
        }

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(request_timeout)
            .build()
            .map_err(|error| format!("mnemos http client could not be built: {error}"))?;
        Ok(Self {
            endpoint,
            client,
            request_timeout,
            credential: None,
        })
    }

    fn url(&self) -> String {
        format!("{}/v1/memories", self.endpoint)
    }

    /// The request body MNEMOS expects: the typed fields plus `tags` under
    /// `metadata`, because `MemoryCreateRequest` has no first-class tags field
    /// and drops unknown keys.
    fn request_body(memory: &MnemosMemory) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("content".to_string(), Value::String(memory.content.clone()));
        if let Some(category) = &memory.category {
            body.insert("category".to_string(), Value::String(category.clone()));
        }
        if let Some(subcategory) = &memory.subcategory {
            body.insert(
                "subcategory".to_string(),
                Value::String(subcategory.clone()),
            );
        }
        if let Some(tags) = &memory.tags {
            let metadata = match body.get("metadata") {
                Some(Value::Object(existing)) => {
                    let mut metadata = existing.clone();
                    metadata.insert("tags".to_string(), Value::from(tags.clone()));
                    metadata
                }
                _ => {
                    let mut metadata = serde_json::Map::new();
                    metadata.insert("tags".to_string(), Value::from(tags.clone()));
                    metadata
                }
            };
            body.insert("metadata".to_string(), Value::Object(metadata));
        }
        Value::Object(body)
    }

    /// MNEMOS answers `201` with the stored memory; the id is a `mem_...`
    /// string. Anything else fails closed.
    fn parse_stored(body: &str) -> std::result::Result<String, String> {
        let value: Value = serde_json::from_str(body)
            .map_err(|error| format!("mnemos response was not JSON: {error}"))?;
        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "mnemos response carried no memory id".to_string())
    }
}

impl MnemosAdapter for HttpMnemosAdapter {
    fn store(&self, memory: &MnemosMemory) -> std::result::Result<String, String> {
        let client = self.client.clone();
        let url = self.url();
        let timeout = self.request_timeout;
        let token = self
            .credential
            .as_ref()
            .ok_or("mnemos bearer credential reference missing")?
            .resolve()?;
        let body = serde_json::to_vec(&Self::request_body(memory))
            .map_err(|error| format!("mnemos request could not be encoded: {error}"))?;
        // Wait for the server's real answer rather than failing the step while a
        // memory write continues: a step output claiming "not recorded" beside a
        // memory that was recorded would put the run history out of sync with
        // MNEMOS.
        super::bridge::run_bridged_to_completion(
            async move {
                let response = client
                    .post(&url)
                    .bearer_auth(&token)
                    .header("Content-Type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(|error| {
                        if error.is_timeout() {
                            format!(
                                "mnemos memory store timed out after {}s",
                                timeout.as_secs_f64()
                            )
                        } else if error.is_connect() {
                            "mnemos memory store could not connect to the endpoint".to_string()
                        } else {
                            "mnemos memory store failed at transport".to_string()
                        }
                    })?;
                let status = response.status();
                if !status.is_success() {
                    // The body is not echoed: it may carry the memory content.
                    return Err(format!(
                        "mnemos memory create returned HTTP {}",
                        status.as_u16()
                    ));
                }
                let text = response
                    .text()
                    .await
                    .map_err(|error| format!("mnemos response body could not be read: {error}"))?;
                Self::parse_stored(&text)
            },
            timeout,
            "mnemos memory store",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingMnemos {
        stored: Mutex<Vec<MnemosMemory>>,
        result: Mutex<Option<std::result::Result<String, String>>>,
    }

    impl MnemosAdapter for RecordingMnemos {
        fn store(&self, memory: &MnemosMemory) -> std::result::Result<String, String> {
            self.stored.lock().unwrap().push(memory.clone());
            self.result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Err("no scripted store result".into()))
        }
    }

    fn ctx() -> CapabilityContext {
        CapabilityContext {
            run_id: "r1".into(),
            sop_name: "s".into(),
            step_number: 1,
            sop_location: None,
        }
    }

    fn decision_payload() -> Value {
        json!({
            "input": {
                "content": "review-escalation: escalate { rung: codex } after 3 non-converging rounds",
                "category": "decisions",
                "subcategory": "review-escalation",
                "tags": ["sop", "review", "codex"]
            }
        })
    }

    #[test]
    fn store_fails_closed_without_adapter() {
        let out = MnemosStoreCapability::new(None)
            .execute(ctx(), decision_payload())
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("[sop.mnemos] endpoint"));
    }

    #[test]
    fn store_records_the_piped_decision_and_returns_the_memory_id() {
        let adapter = Arc::new(RecordingMnemos {
            result: Mutex::new(Some(Ok("mem_abc".into()))),
            ..RecordingMnemos::default()
        });
        let out = MnemosStoreCapability::new(Some(adapter.clone()))
            .execute(ctx(), decision_payload())
            .unwrap();
        assert!(out.success, "expected success, got {out:?}");
        assert_eq!(out.output["memory_id"], "mem_abc");
        assert_eq!(out.output["category"], "decisions");
        assert_eq!(out.output["tags"], json!(["sop", "review", "codex"]));

        let stored = adapter.stored.lock().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].subcategory.as_deref(), Some("review-escalation"));
        assert!(stored[0].content.contains("codex"));
    }

    #[test]
    fn store_reads_an_authored_content_when_nothing_was_piped() {
        let adapter = Arc::new(RecordingMnemos {
            result: Mutex::new(Some(Ok("mem_1".into()))),
            ..RecordingMnemos::default()
        });
        let out = MnemosStoreCapability::new(Some(adapter.clone()))
            .execute(
                ctx(),
                json!({"content": "authored memory", "category": "facts"}),
            )
            .unwrap();
        assert!(out.success);
        assert_eq!(adapter.stored.lock().unwrap()[0].content, "authored memory");
    }

    #[test]
    fn store_requires_non_empty_content() {
        let adapter = Arc::new(RecordingMnemos {
            result: Mutex::new(Some(Ok("mem_1".into()))),
            ..RecordingMnemos::default()
        });
        for payload in [json!({}), json!({"content": "   "})] {
            let out = MnemosStoreCapability::new(Some(adapter.clone()))
                .execute(ctx(), payload)
                .unwrap();
            assert!(!out.success);
            assert!(out.error.unwrap().contains("content"));
        }
        assert!(adapter.stored.lock().unwrap().is_empty());
    }

    #[test]
    fn store_rejects_a_malformed_tag_list_before_writing() {
        let adapter = Arc::new(RecordingMnemos {
            result: Mutex::new(Some(Ok("mem_1".into()))),
            ..RecordingMnemos::default()
        });
        let out = MnemosStoreCapability::new(Some(adapter.clone()))
            .execute(ctx(), json!({"content": "c", "tags": "review,codex"}))
            .unwrap();
        assert!(!out.success);
        assert!(out.error.unwrap().contains("tags"));
        assert!(adapter.stored.lock().unwrap().is_empty());
    }

    #[test]
    fn store_maps_a_server_failure_to_a_capability_failure() {
        let adapter = Arc::new(RecordingMnemos {
            result: Mutex::new(Some(Err("mnemos memory create returned HTTP 422".into()))),
            ..RecordingMnemos::default()
        });
        let out = MnemosStoreCapability::new(Some(adapter))
            .execute(ctx(), decision_payload())
            .unwrap();
        assert!(!out.success);
        let error = out.error.unwrap();
        assert!(error.contains("HTTP 422"));
        assert!(
            !error.contains("codex"),
            "the memory content must not ride back out through an error: {error}"
        );
    }

    // ── request body shape ────────────────────────────────────────

    #[test]
    fn request_body_carries_tags_under_metadata() {
        let body = HttpMnemosAdapter::request_body(&MnemosMemory {
            content: "decision".into(),
            category: Some("decisions".into()),
            subcategory: Some("review-escalation".into()),
            tags: Some(vec!["sop".into(), "codex".into()]),
        });
        assert_eq!(body["content"], "decision");
        assert_eq!(body["category"], "decisions");
        assert_eq!(body["subcategory"], "review-escalation");
        assert_eq!(body["metadata"]["tags"], json!(["sop", "codex"]));
        assert!(
            body.get("tags").is_none(),
            "a top-level tags key would be dropped by MemoryCreateRequest"
        );
    }

    #[test]
    fn request_body_omits_unset_fields() {
        let body = HttpMnemosAdapter::request_body(&MnemosMemory {
            content: "bare".into(),
            category: None,
            subcategory: None,
            tags: None,
        });
        assert_eq!(body.as_object().unwrap().len(), 1);
        assert_eq!(body["content"], "bare");
    }

    // ── HTTP adapter against a local mock MNEMOS ──────────────────

    fn mock_mnemos() -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Json, Router, http::StatusCode, routing::post};
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/v1/memories",
                post(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").unwrap(),
                        "Bearer CANARY_DOCTOR_TOKEN_2468"
                    );
                    (
                        StatusCode::CREATED,
                        Json(json!({"id": "mem_9f3", "content": "stored"})),
                    )
                }),
            )
            .route(
                "/boom/v1/memories",
                post(|| async { (StatusCode::UNPROCESSABLE_ENTITY, "content rejected") }),
            )
            .route(
                "/broken/v1/memories",
                post(|| async { (StatusCode::CREATED, "<html>not json</html>") }),
            )
            .route(
                "/noid/v1/memories",
                post(|| async { (StatusCode::CREATED, Json(json!({"ok": true}))) }),
            )
            .route(
                "/slow/v1/memories",
                post(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    (StatusCode::CREATED, Json(json!({"id": "mem_late"})))
                }),
            );

        let server = zeroclaw_spawn::spawn!(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.expect("mock mnemos serve");
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_store_posts_and_returns_the_memory_id() {
        let (base, server) = mock_mnemos();
        let adapter = HttpMnemosAdapter::new_with_credential(
            &base,
            Duration::from_secs(5),
            super::super::credential::BearerCredentialRef::TestToken(
                "CANARY_DOCTOR_TOKEN_2468".into(),
            ),
        )
        .unwrap();
        let memory = MnemosMemory {
            content: "review-escalation decided".into(),
            category: Some("decisions".into()),
            subcategory: Some("review-escalation".into()),
            tags: Some(vec!["sop".into()]),
        };
        let id = tokio::task::spawn_blocking(move || adapter.store(&memory))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, "mem_9f3");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_store_names_the_status_without_echoing_the_body() {
        let (base, server) = mock_mnemos();
        let adapter = HttpMnemosAdapter::new_with_credential(
            &format!("{base}/boom"),
            Duration::from_secs(5),
            super::super::credential::BearerCredentialRef::TestToken(
                "CANARY_DOCTOR_TOKEN_2468".into(),
            ),
        )
        .unwrap();
        let memory = MnemosMemory {
            content: "secret decision body".into(),
            category: None,
            subcategory: None,
            tags: None,
        };
        let error = tokio::task::spawn_blocking(move || adapter.store(&memory))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("HTTP 422"), "got {error}");
        assert!(
            !error.contains("secret decision body"),
            "body leaked: {error}"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_store_fails_closed_on_a_malformed_or_id_less_body() {
        let (base, server) = mock_mnemos();
        for (root, needle) in [("broken", "not JSON"), ("noid", "no memory id")] {
            let adapter = HttpMnemosAdapter::new_with_credential(
                &format!("{base}/{root}"),
                Duration::from_secs(5),
                super::super::credential::BearerCredentialRef::TestToken(
                    "CANARY_DOCTOR_TOKEN_2468".into(),
                ),
            )
            .unwrap();
            let memory = MnemosMemory {
                content: "c".into(),
                category: None,
                subcategory: None,
                tags: None,
            };
            let error = tokio::task::spawn_blocking(move || adapter.store(&memory))
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.contains(needle), "{root}: got {error}");
        }
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_store_times_out_on_an_endpoint_that_never_answers() {
        let (base, server) = mock_mnemos();
        let adapter = HttpMnemosAdapter::new_with_credential(
            &format!("{base}/slow"),
            Duration::from_millis(200),
            super::super::credential::BearerCredentialRef::TestToken(
                "CANARY_DOCTOR_TOKEN_2468".into(),
            ),
        )
        .unwrap();
        let memory = MnemosMemory {
            content: "c".into(),
            category: None,
            subcategory: None,
            tags: None,
        };
        let started = std::time::Instant::now();
        let error = tokio::task::spawn_blocking(move || adapter.store(&memory))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("timed out"), "got {error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        server.abort();
    }

    #[test]
    fn adapter_refuses_an_empty_endpoint_and_a_zero_timeout() {
        let error = HttpMnemosAdapter::new("  ", Duration::from_secs(5)).unwrap_err();
        assert!(error.contains("endpoint"), "got {error}");
        let error = HttpMnemosAdapter::new("http://mnemos", Duration::ZERO).unwrap_err();
        assert!(error.contains("timeout"), "got {error}");
    }
}
