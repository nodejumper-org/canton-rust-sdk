//! JSON Ledger API client (HTTP).
//!
//! The JSON transport mirrors the gRPC client over Canton's HTTP JSON Ledger
//! API v2: read the version/offset, **submit commands**, read the **active
//! contract set** and **updates** as bounded JSON arrays, and — for a
//! deployment that exposes nothing else — the **package** and **party**
//! reads and writes `canton-admin` offers over gRPC. It shares the SDK error
//! model and the same [`Auth`] as the gRPC client.
//!
//! Values use the Daml-LF JSON encoding: a record is a JSON object keyed by
//! field name, a party is a string, a `TextMap` is a JSON object. Reads return
//! `serde_json::Value` (the M1 dynamic path); typed bindings land in M2.
//!
//! The blocking read endpoints are capped by the node's
//! `http-list-max-elements-limit` and return `413` past it — pass a `limit` (or
//! a bounded offset range). WebSocket streaming for unbounded tails is a
//! separate transport.

use std::sync::Arc;

use canton_auth::TokenProvider;
use canton_core::telemetry::{self, TRANSPORT_JSON};
use canton_core::{Auth, Error, Result};
use canton_proto::com::daml::ledger::api::v2::admin;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A client for the Canton **JSON** Ledger API over HTTP.
#[derive(Clone)]
pub struct JsonClient {
    base_url: String,
    http: reqwest::Client,
    auth: Auth,
    /// Kept for the WebSocket handshake (feature `ws`); the HTTP client bakes
    /// its TLS settings into `http` at `with_tls` time.
    tls: Option<canton_core::TlsConfig>,
    retry: Option<canton_core::RetryConfig>,
    /// The largest WebSocket frame this client will accept, in bytes. Only the
    /// WS lane has a ceiling to raise: `reqwest` puts no limit on an HTTP
    /// response body, so the `POST` lane reads whatever the participant sends.
    max_decoding_message_size: usize,
    /// How long one HTTP attempt may take. Applied per request rather than on
    /// the `reqwest` client, so it holds however the client was built and
    /// whatever order the builders were called in.
    timeout: std::time::Duration,
}

/// How long one JSON request may take before it is abandoned.
///
/// The same 30 seconds the gRPC channel uses, and for the same reason: without
/// it there is no bound at all. `reqwest` applies no timeout unless asked, so a
/// participant that accepts the connection and then stops answering holds the
/// caller's task open for as long as the process runs.
const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Hand-written for the same reason [`Config`]'s is: a base URL can carry
/// credentials in its userinfo (`https://user:secret@host`), and the derived
/// `Debug` printed them verbatim — one `tracing` field holding a client, or one
/// `{:?}` in a log line, was enough.
///
/// The `reqwest` client is left out entirely — `finish_non_exhaustive` says so
/// rather than pretending otherwise — because its internals describe a
/// connection pool, not this client.
///
/// [`Config`]: canton_core::Config
impl std::fmt::Debug for JsonClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonClient")
            .field("base_url", &canton_core::redact_url(&self.base_url))
            .field("auth", &self.auth)
            .field("tls", &self.tls)
            .field("retry", &self.retry)
            .field("max_decoding_message_size", &self.max_decoding_message_size)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct VersionResponse {
    version: String,
}

#[derive(Deserialize)]
struct LedgerEndResponse {
    offset: i64,
}

#[derive(Deserialize)]
struct PackagesResponse {
    #[serde(rename = "packageIds", default)]
    package_ids: Vec<String>,
}

#[derive(Deserialize)]
struct PackageStatusResponse {
    #[serde(rename = "packageStatus")]
    package_status: String,
}

#[derive(Deserialize)]
struct ParticipantIdResponse {
    #[serde(rename = "participantId")]
    participant_id: String,
}

/// `PartyDetails` as the JSON Ledger API spells it. Private: what leaves this
/// module is the gRPC message, so a caller switching transports keeps the
/// type as well as the vocabulary.
#[derive(Deserialize, Serialize)]
struct PartyDetailsWire {
    party: String,
    #[serde(
        rename = "isLocal",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    is_local: bool,
    #[serde(
        rename = "localMetadata",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    local_metadata: Option<ObjectMetaWire>,
    #[serde(
        rename = "identityProviderId",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    identity_provider_id: String,
}

#[derive(Deserialize, Serialize, Default)]
struct ObjectMetaWire {
    #[serde(
        rename = "resourceVersion",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    resource_version: String,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    annotations: std::collections::HashMap<String, String>,
}

impl From<PartyDetailsWire> for admin::PartyDetails {
    fn from(wire: PartyDetailsWire) -> Self {
        admin::PartyDetails {
            party: wire.party,
            is_local: wire.is_local,
            local_metadata: wire.local_metadata.map(|meta| admin::ObjectMeta {
                resource_version: meta.resource_version,
                annotations: meta.annotations,
            }),
            identity_provider_id: wire.identity_provider_id,
        }
    }
}

impl From<&admin::PartyDetails> for PartyDetailsWire {
    fn from(details: &admin::PartyDetails) -> Self {
        PartyDetailsWire {
            party: details.party.clone(),
            is_local: details.is_local,
            local_metadata: details.local_metadata.as_ref().map(|meta| ObjectMetaWire {
                resource_version: meta.resource_version.clone(),
                annotations: meta.annotations.clone(),
            }),
            identity_provider_id: details.identity_provider_id.clone(),
        }
    }
}

#[derive(Deserialize)]
struct ListKnownPartiesResponse {
    #[serde(rename = "partyDetails", default)]
    party_details: Vec<PartyDetailsWire>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: String,
}

#[derive(Deserialize)]
struct PartiesResponse {
    #[serde(rename = "partyDetails", default)]
    party_details: Vec<PartyDetailsWire>,
}

#[derive(Deserialize)]
struct PartyDetailsResponse {
    #[serde(rename = "partyDetails")]
    party_details: PartyDetailsWire,
}

#[derive(Serialize)]
struct AllocatePartyWire<'a> {
    #[serde(rename = "partyIdHint", skip_serializing_if = "str::is_empty")]
    party_id_hint: &'a str,
    #[serde(rename = "localMetadata", skip_serializing_if = "Option::is_none")]
    local_metadata: Option<ObjectMetaWire>,
    #[serde(rename = "identityProviderId", skip_serializing_if = "str::is_empty")]
    identity_provider_id: &'a str,
    #[serde(rename = "synchronizerId", skip_serializing_if = "str::is_empty")]
    synchronizer_id: &'a str,
    #[serde(rename = "userId", skip_serializing_if = "str::is_empty")]
    user_id: &'a str,
}

#[derive(Serialize)]
struct UpdatePartyDetailsWire {
    #[serde(rename = "partyDetails")]
    party_details: PartyDetailsWire,
    #[serde(rename = "updateMask")]
    update_mask: FieldMaskWire,
}

#[derive(Serialize)]
struct FieldMaskWire {
    paths: Vec<String>,
}

/// What to allocate, for [`JsonClient::allocate_party_with`].
///
/// [`JsonClient::allocate_party`] covers the common case — a hint and nothing
/// else. This is the rest of `POST /v2/parties`: the synchronizer to allocate
/// on (required once the participant is connected to more than one), the user
/// that should be able to act as the new party, an identity provider, and
/// participant-local annotations.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct AllocateParty {
    party_id_hint: String,
    annotations: std::collections::HashMap<String, String>,
    identity_provider_id: String,
    synchronizer_id: String,
    user_id: String,
}

impl AllocateParty {
    /// An allocation with nothing chosen: the participant picks the id.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Suggest the local part of the party id (`<hint>::<fingerprint>`).
    #[must_use]
    pub fn with_hint(mut self, party_id_hint: impl Into<String>) -> Self {
        self.party_id_hint = party_id_hint.into();
        self
    }

    /// Store one participant-local annotation with the party.
    #[must_use]
    pub fn with_annotation(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.annotations.insert(key.into(), value.into());
        self
    }

    /// Manage the party under this identity provider.
    #[must_use]
    pub fn with_identity_provider_id(mut self, identity_provider_id: impl Into<String>) -> Self {
        self.identity_provider_id = identity_provider_id.into();
        self
    }

    /// Allocate on this synchronizer. Optional while the participant is
    /// connected to one; required once it is connected to several.
    #[must_use]
    pub fn with_synchronizer_id(mut self, synchronizer_id: impl Into<String>) -> Self {
        self.synchronizer_id = synchronizer_id.into();
        self
    }

    /// Grant this user the right to act as the new party.
    #[must_use]
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = user_id.into();
        self
    }

    fn wire(&self) -> AllocatePartyWire<'_> {
        AllocatePartyWire {
            party_id_hint: &self.party_id_hint,
            local_metadata: (!self.annotations.is_empty()).then(|| ObjectMetaWire {
                resource_version: String::new(),
                annotations: self.annotations.clone(),
            }),
            identity_provider_id: &self.identity_provider_id,
            synchronizer_id: &self.synchronizer_id,
            user_id: &self.user_id,
        }
    }
}

/// A set of commands to submit over the JSON transport (dynamic path).
///
/// Build with [`JsonCommands::new`] then add commands ([`JsonCommands::add_create`]
/// or [`JsonCommands::add_command`]) and optional metadata. `command_id`
/// defaults to a fresh UUID so ledger-side de-duplication behaves correctly.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonCommands {
    command_id: String,
    act_as: Vec<String>,
    commands: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    read_as: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    synchronizer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    disclosed_contracts: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    package_id_selection_preference: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deduplication_period: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_ledger_time_abs: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_ledger_time_rel: Option<Value>,
}

impl JsonCommands {
    /// Start a command set acting as `act_as`, with a generated `command_id`
    /// and no commands yet.
    #[must_use]
    pub fn new(act_as: Vec<String>) -> Self {
        Self {
            command_id: format!("sdk-{}", uuid::Uuid::new_v4()),
            act_as,
            commands: Vec::new(),
            user_id: None,
            read_as: Vec::new(),
            workflow_id: None,
            synchronizer_id: None,
            submission_id: None,
            disclosed_contracts: Vec::new(),
            package_id_selection_preference: Vec::new(),
            deduplication_period: None,
            min_ledger_time_abs: None,
            min_ledger_time_rel: None,
        }
    }

    /// Set an explicit change-ID `command_id` (for exactly-once / de-duplication).
    #[must_use]
    pub fn with_command_id(mut self, command_id: impl Into<String>) -> Self {
        self.command_id = command_id.into();
        self
    }

    /// This command set's complete identity — available before it is sent, and
    /// the only way back to the outcome of a submission whose result was lost.
    #[must_use]
    pub fn change_id(&self) -> crate::ChangeId {
        crate::ChangeId::new(
            self.user_id.clone().unwrap_or_default(),
            self.act_as.clone(),
            self.command_id.clone(),
        )
    }

    /// Set the acting user id (defaults to the one derived from the token).
    #[must_use]
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    /// Add read-as parties.
    #[must_use]
    pub fn with_read_as(mut self, read_as: Vec<String>) -> Self {
        self.read_as = read_as;
        self
    }

    /// Set the workflow id.
    #[must_use]
    pub fn with_workflow_id(mut self, workflow_id: impl Into<String>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    /// Pin the submission to a specific synchronizer.
    #[must_use]
    pub fn with_synchronizer_id(mut self, synchronizer_id: impl Into<String>) -> Self {
        self.synchronizer_id = Some(synchronizer_id.into());
        self
    }

    /// Add a `CreateCommand` for `template_id` (`"<pkg>:<Module>:<Entity>"`) with
    /// `create_arguments` in Daml-LF JSON (a record is an object keyed by field).
    #[must_use]
    pub fn add_create(mut self, template_id: impl Into<String>, create_arguments: Value) -> Self {
        // Build the object directly (rather than `json!`) so `create_arguments`
        // is moved in, not cloned.
        let mut create = serde_json::Map::new();
        create.insert("templateId".to_string(), Value::String(template_id.into()));
        create.insert("createArguments".to_string(), create_arguments);
        let mut command = serde_json::Map::new();
        command.insert("CreateCommand".to_string(), Value::Object(create));
        self.commands.push(Value::Object(command));
        self
    }

    /// Add a raw command value (e.g. an `ExerciseCommand`), for shapes the
    /// convenience builders don't cover.
    #[must_use]
    pub fn add_command(mut self, command: Value) -> Self {
        self.commands.push(command);
        self
    }

    /// Set an explicit submission id, to correlate this particular submission
    /// attempt in completions. Defaults to participant-generated.
    #[must_use]
    pub fn with_submission_id(mut self, submission_id: impl Into<String>) -> Self {
        self.submission_id = Some(submission_id.into());
        self
    }

    /// Attach a disclosed contract (raw JSON: `{"templateId": …,
    /// "contractId": …, "createdEventBlob": …, "synchronizerId": …}`, with the
    /// blob obtained from a read with created-event blobs enabled). May be
    /// called repeatedly.
    #[must_use]
    pub fn add_disclosed_contract(mut self, contract: Value) -> Self {
        self.disclosed_contracts.push(contract);
        self
    }

    /// Restrict package selection for interpretation to these package ids
    /// (at most one preference per package name) — the SCU upgrade pin.
    #[must_use]
    pub fn with_package_id_selection_preference(mut self, package_ids: Vec<String>) -> Self {
        self.package_id_selection_preference = package_ids;
        self
    }

    /// Set the de-duplication period (raw JSON, e.g.
    /// `{"DeduplicationDuration": {"value": {"duration": "5s"}}}`), matching
    /// the JSON API's `deduplicationPeriod` encoding.
    #[must_use]
    pub fn with_deduplication_period(mut self, period: Value) -> Self {
        self.deduplication_period = Some(period);
        self
    }

    /// Set the absolute lower bound for the ledger-effective time (raw JSON,
    /// an ISO-8601 timestamp string). Mutually exclusive with
    /// [`Self::with_min_ledger_time_rel`].
    #[must_use]
    pub fn with_min_ledger_time_abs(mut self, time: Value) -> Self {
        self.min_ledger_time_abs = Some(time);
        self
    }

    /// Set the relative lower bound for the ledger-effective time (raw JSON,
    /// a proto duration like `"5s"`). Mutually exclusive with
    /// [`Self::with_min_ledger_time_abs`].
    #[must_use]
    pub fn with_min_ledger_time_rel(mut self, duration: Value) -> Self {
        self.min_ledger_time_rel = Some(duration);
        self
    }
}

/// The response to a successful `submit-and-wait` — the lighter of the two
/// waiting submissions, which reports where the command landed without
/// returning the transaction itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct JsonSubmitAndWaitResponse {
    /// The id of the transaction the command produced.
    pub update_id: String,
    /// The offset of the completion.
    pub completion_offset: i64,
}

/// The response to a successful `submit-and-wait-for-transaction`.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct JsonSubmitResponse {
    /// The committed transaction.
    pub transaction: JsonTransaction,
}

/// A committed transaction from the JSON transport. Top-level fields are typed;
/// `events` stay as raw JSON (the M1 dynamic path).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct JsonTransaction {
    /// The update id (globally unique).
    pub update_id: String,
    /// The submitter-provided command id (empty if not echoed).
    #[serde(default)]
    pub command_id: String,
    /// The workflow id (empty if unset).
    #[serde(default)]
    pub workflow_id: String,
    /// The ledger offset at which this transaction was committed.
    pub offset: i64,
    /// The synchronizer that sequenced the transaction.
    #[serde(default)]
    pub synchronizer_id: String,
    /// Ledger-effective time (ISO-8601).
    #[serde(default)]
    pub effective_at: String,
    /// Record time (ISO-8601).
    #[serde(default)]
    pub record_time: String,
    /// The events, each a tagged object (`{"CreatedEvent": …}` / `{"ArchivedEvent": …}`).
    #[serde(default)]
    pub events: Vec<Value>,
}

/// The request body for an ACS snapshot at `active_at_offset` (POST and WS).
/// Built through [`crate::request::ActiveContractsRequest`], so the plain and
/// builder-driven methods share one body producer.
fn active_contracts_request(parties: &[String], active_at_offset: i64) -> Value {
    crate::request::ActiveContractsRequest::new(parties.to_vec(), active_at_offset).json_body()
}

/// The request body for updates over `(begin_exclusive, end_inclusive]` (POST
/// and WS); omit `end_inclusive` for an unbounded tail. Built through
/// [`crate::request::UpdatesRequest`] — `LEDGER_EFFECTS`, wildcard filters,
/// reassignments included — the same defaults as the gRPC lane, so both
/// transports yield the same event set for the same query.
fn updates_request(parties: &[String], begin_exclusive: i64, end_inclusive: Option<i64>) -> Value {
    let mut request = crate::request::UpdatesRequest::new(parties.to_vec(), begin_exclusive);
    if let Some(end) = end_inclusive {
        request = request.until(end);
    }
    request.json_body()
}

/// The request body for command completions from `begin_exclusive` (WS).
#[cfg(feature = "ws")]
fn completions_request(parties: &[String], begin_exclusive: i64) -> Value {
    crate::request::CompletionsRequest::new(parties.to_vec(), begin_exclusive).json_body()
}

/// Whether a failed submission is the participant refusing a command it already
/// has: the error id `DUPLICATE_COMMAND`, or the gRPC code `ALREADY_EXISTS`
/// that Canton assigns it (`grpcCodeValue` in a JSON body).
///
/// The HTTP status alone does not say: Canton's JSON lane maps `ALREADY_EXISTS`
/// *and* `ABORTED` to 409, and `PARTICIPANT_BACKPRESSURE` is the latter, so a
/// bare 409 on a retry could be a node that never accepted anything. Nor does
/// the text: a body that merely mentions `DUPLICATE_COMMAND` in a cause string
/// is not the error itself. Anything that is not the duplicate goes back to
/// the retry loop to be classified.
fn is_duplicate_submission(error: &Error) -> bool {
    error
        .error_info()
        .is_some_and(|info| info.reason == "DUPLICATE_COMMAND")
        || error.code() == Some(tonic::Code::AlreadyExists)
}

/// The HTTP client every JSON lane starts from. Redirects are not followed:
/// the requests carry a bearer token and, on a submission, a command body,
/// and a 3xx from the participant's address would have `reqwest` replay both
/// wherever the redirect points. A participant does not redirect; anything
/// that does is answered as the status it sent, which is not retried.
fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
}

/// Percent-encode `value` as one path segment or one query value: everything
/// outside RFC 3986's unreserved set is encoded, so a page token carrying `&`
/// or a party id carrying `::` arrives as one value rather than as syntax.
fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                // Writing to a String cannot fail.
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// A caller-supplied identifier as a path segment. Empty, or carrying
/// whitespace, is a caller mistake rather than something to encode and send:
/// the participant would answer about a party that does not exist, and the
/// caller would learn only that.
///
/// `.` and `..` are refused too: the encoding leaves them as they are, and
/// URL parsing then resolves them against the path, so the request would
/// address another resource.
fn segment(kind: &str, value: &str) -> Result<String> {
    if matches!(value, "" | "." | "..") || value.chars().any(char::is_whitespace) {
        return Err(Error::InvalidRequest(format!(
            "{kind} {value:?} cannot form a path segment"
        )));
    }
    Ok(encode(value))
}

/// Add W3C trace-context headers to an outgoing request (a no-op without the
/// `otel` feature, or when no OpenTelemetry context is active).
fn with_trace_context(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    #[cfg(feature = "otel")]
    {
        let mut headers = reqwest::header::HeaderMap::new();
        canton_core::telemetry::otel::inject_trace_context(&mut headers);
        if !headers.is_empty() {
            return request.headers(headers);
        }
    }
    request
}

/// How much of an error body is kept. The status is the verdict; the body is
/// context for a log line, and a participant (or whatever answers in its
/// place) does not get to size the error the caller stores and prints.
const ERROR_BODY_CAP: usize = 64 * 1024;

/// Validate an HTTP response and deserialize its JSON body, reading at most
/// `cap` bytes of it: the JSON lane's counterpart to the gRPC decoding limit,
/// so a hostile or broken node cannot make the client allocate without bound.
async fn read_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    path: &str,
    cap: usize,
) -> Result<T> {
    // Non-2xx carries its status (e.g. `413` past the node's list cap, `401`
    // for a bad token), so callers can branch and retry 5xx/429.
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = read_body(response, ERROR_BODY_CAP, path)
            .await
            .unwrap_or_else(|e| format!("<body not read: {e}>"));
        return Err(Error::http_at(status, body, path));
    }
    let body = read_body(response, cap, path).await?;
    // A malformed body is a deserialization error (Error::Json), not a bad request.
    serde_json::from_str::<T>(&body).map_err(Error::from)
}

/// Read a response body, refusing one that declares or grows past `cap`.
/// `reqwest`'s own `text()` reads to the end whatever the size; this reads
/// chunk by chunk and stops at the cap, so the bound holds for a chunked
/// stream with no `Content-Length` as much as for a declared one.
async fn read_body(mut response: reqwest::Response, cap: usize, path: &str) -> Result<String> {
    if let Some(declared) = response
        .content_length()
        .filter(|declared| usize::try_from(*declared).map_or(true, |n| n > cap))
    {
        {
            return Err(Error::UnexpectedResponse(format!(
                "{path} answered with a {declared}-byte body, above the {cap}-byte limit \
                 (raise it with `with_max_decoding_message_size` if it is expected)"
            )));
        }
    }
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| Error::Connection(format!("reading json body from {path} failed: {e}")))?
    {
        if buffer.len() + chunk.len() > cap {
            return Err(Error::UnexpectedResponse(format!(
                "{path} answered with a body above the {cap}-byte limit \
                 (raise it with `with_max_decoding_message_size` if it is expected)"
            )));
        }
        buffer.extend_from_slice(&chunk);
    }
    String::from_utf8(buffer).map_err(|e| {
        Error::UnexpectedResponse(format!(
            "{path} answered with a body that is not UTF-8: {e}"
        ))
    })
}

/// Upgrade an `http://` base URL to `https://` when TLS is configured.
///
/// Both JSON lanes select TLS by URL scheme: `reqwest` for HTTP, and
/// [`ws_url`](crate::ws) (`http`→`ws`, `https`→`wss`) for WebSocket. So a
/// `JsonClient` given an `http://` base URL together with `with_tls` would send
/// plaintext HTTP with the certificates unused and open a `ws://` socket. This
/// normalises the scheme so TLS is actually applied, matching the gRPC channel
/// builder. Detection is case-insensitive; `ws://` becomes `wss://` for the
/// same reason, and anything else (already `https://`, or another scheme) is
/// left unchanged — the HTTPS client refuses a non-`https` URL, and the WS
/// lane a non-`wss` one, so it fails rather than going out in plaintext.
fn upgrade_base_url_for_tls(base_url: &str) -> String {
    let has_scheme = |scheme: &str| {
        base_url
            .get(..scheme.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
    };
    if has_scheme("http://") {
        format!("https://{}", base_url.get(7..).unwrap_or_default())
    } else if has_scheme("ws://") {
        format!("wss://{}", base_url.get(5..).unwrap_or_default())
    } else {
        base_url.to_string()
    }
}

/// Refuse a base URL whose query or fragment a request path would land in.
/// Paths are appended to the base as text, so `…/ledger?tenant=a` sent
/// `GET /ledger?tenant=a/v2/version`, and `…/ledger#x` sent every request,
/// submissions included, to `/ledger`.
pub(crate) fn check_base_url(base_url: &str) -> Result<()> {
    if base_url.contains(['?', '#']) {
        return Err(Error::InvalidRequest(format!(
            "the JSON API base URL {} has a query or a fragment, which the request path \
             would be appended to",
            canton_core::redact_url(base_url)
        )));
    }
    Ok(())
}

impl JsonClient {
    /// Create a JSON client for `base_url` (e.g. `http://localhost:3975`), with
    /// no authentication. A trailing slash on `base_url` is tolerated, and so
    /// is whitespace around it.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url: String = base_url.into();
        // A backslash is a slash to URL parsing, so it is trimmed with them.
        let base_url = base_url.trim().trim_end_matches(['/', '\\']).to_string();
        Self {
            base_url,
            http: http_client_builder()
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            auth: Auth::None,
            tls: None,
            retry: None,
            max_decoding_message_size: canton_core::DEFAULT_MAX_DECODING_MESSAGE_SIZE,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Build a client from a local development network exported into the
    /// environment — the JSON counterpart to [`Config::from_env`].
    ///
    /// ```text
    /// eval "$(canton-devkit localnet env demo)"
    /// ```
    ///
    /// reads `CANTON_JSON_LEDGER_API_URL` and the default participant's JWT.
    /// See [`canton_core::localnet`] for the full contract.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRequest`] when no JSON endpoint is exported,
    /// naming the variable and the command that produces it. A missing token is
    /// not an error: an unauthenticated LocalNet is a normal target.
    ///
    /// [`Config::from_env`]: canton_core::Config::from_env
    pub fn from_env() -> Result<Self> {
        Self::for_role(None)
    }

    /// The same, for a participant other than the default: `"app-user"`,
    /// `"sv"`, or any role the exporter knows.
    ///
    /// # Errors
    /// As [`Self::from_env`], naming that role's variable.
    pub fn from_env_for(role: &str) -> Result<Self> {
        Self::for_role(Some(role))
    }

    fn for_role(role: Option<&str>) -> Result<Self> {
        use canton_core::localnet;

        let base_url = localnet::json_endpoint(role).ok_or_else(|| {
            let variable = match role {
                None => "CANTON_JSON_LEDGER_API_URL".to_string(),
                Some(role) => format!(
                    "CANTON_{}_JSON_LEDGER_API_URL",
                    role.to_uppercase().replace('-', "_")
                ),
            };
            Error::InvalidRequest(format!(
                "no JSON ledger endpoint in the environment: set {variable}. \
                 A local network exports it with `canton-devkit localnet env <instance>`; \
                 run that through `eval` first."
            ))
        })?;
        let client = Self::new(base_url);
        Ok(match localnet::token(role) {
            Some(token) => client.with_token(token),
            None => client,
        })
    }

    /// How long one HTTP attempt may take (default 30s), the JSON lane's
    /// counterpart to [`Config::with_timeout`].
    ///
    /// `reqwest` imposes no timeout of its own, so without this a request to a
    /// participant that accepts the connection and then goes quiet never
    /// returns. Applied per attempt: under [`Self::with_retry`] each try gets
    /// the full budget, matching how the gRPC channel's timeout composes with
    /// its retries.
    ///
    /// The clock covers the whole exchange — connecting, sending, and reading
    /// the response body — so it is a real bound rather than a bound on the
    /// first byte.
    ///
    /// [`Config::with_timeout`]: canton_core::Config::with_timeout
    #[must_use]
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The largest WebSocket message this client will accept, in bytes —
    /// the JSON lane's counterpart to [`Config::with_max_decoding_message_size`],
    /// and the same default.
    ///
    /// A WS stream carries the same payloads the gRPC one does, so it needs the
    /// same ceiling. Left alone, `tungstenite` applies its own: 64 MiB per
    /// message and **16 MiB per frame**, the second of which is the one a large
    /// update meets first. Both are set from this value, so a frame is capped
    /// only by what the caller asked for.
    ///
    /// The HTTP lane reads response bodies under the same ceiling, so this is
    /// also the largest JSON response a request accepts.
    ///
    /// [`Config::with_max_decoding_message_size`]: canton_core::Config::with_max_decoding_message_size
    #[must_use]
    pub fn with_max_decoding_message_size(mut self, bytes: usize) -> Self {
        self.max_decoding_message_size = bytes;
        self
    }

    /// Retry requests on retriable errors (category-first classification of
    /// the participant's error body, transient HTTP statuses, connection
    /// failures) with exponential backoff, honouring a server-recommended
    /// retry delay — the same policy as the gRPC client's unary retries.
    /// Off by default. Safe for command submission too: the command id in
    /// the body stays fixed across attempts, so the participant de-duplicates.
    /// Streaming (the WS lane) resumes via its own reconnect policy instead.
    #[must_use]
    pub fn with_retry(mut self, retry: canton_core::RetryConfig) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Use TLS for the HTTP connection: a custom CA (server-side TLS against a
    /// private/self-signed server) and/or a client identity (mutual TLS). This
    /// is a terminal builder step — call it last, after [`Self::with_token`] /
    /// [`Self::with_oidc`].
    ///
    /// An `http://` base URL is normalised to `https://` so TLS is never
    /// silently downgraded: `reqwest` selects TLS from the URL scheme (not from
    /// the configured certificates), and the WebSocket lane maps `http`→`ws` /
    /// `https`→`wss` the same way, so an `http://` base URL with `with_tls`
    /// would otherwise send plaintext HTTP and open a `ws://` socket with the
    /// certificates unused. Detection is case-insensitive, mirroring the gRPC
    /// channel builder (`canton-core`'s `resolve_endpoint`).
    ///
    /// `TlsConfig::domain_name` is not applied here: `reqwest` derives SNI
    /// from the request URL (it is a gRPC/`tonic` knob).
    ///
    /// # Errors
    /// Returns [`Error::InvalidRequest`] if a certificate/identity PEM is
    /// invalid or the HTTPS client cannot be built.
    pub fn with_tls(mut self, tls: &canton_core::TlsConfig) -> Result<Self> {
        // The scheme rewrite below only recognises `http://`. A base it does
        // not recognise — `http:/host`, or a scheme with a tab in it, both of
        // which URL parsing reads as `http://host` — would otherwise go out
        // in plaintext with the bearer token, so the client refuses anything
        // that is not `https`.
        let mut builder = http_client_builder().https_only(true);
        if let Some(ca) = &tls.ca_certificate_pem {
            let cert = reqwest::Certificate::from_pem(ca)
                .map_err(|e| Error::InvalidRequest(format!("invalid CA certificate: {e}")))?;
            builder = builder.add_root_certificate(cert);
        }
        if let Some((cert, key)) = &tls.client_identity_pem {
            // reqwest/rustls expects one PEM blob: certificate chain then key.
            let mut pem = cert.clone();
            pem.push(b'\n');
            pem.extend_from_slice(key);
            let identity = reqwest::Identity::from_pem(&pem)
                .map_err(|e| Error::InvalidRequest(format!("invalid client identity: {e}")))?;
            builder = builder.identity(identity);
        }
        self.http = builder
            .build()
            .map_err(|e| Error::InvalidRequest(format!("building the HTTPS client failed: {e}")))?;
        self.base_url = upgrade_base_url_for_tls(&self.base_url);
        self.tls = Some(tls.clone());
        Ok(self)
    }

    /// Authenticate with a fixed bearer token.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.auth = Auth::Static(token.into());
        self
    }

    /// Authenticate with an OIDC token provider (client-credentials, auto-refresh).
    #[must_use]
    pub fn with_oidc(mut self, provider: TokenProvider) -> Self {
        self.auth = Auth::Dynamic(Arc::new(provider));
        self
    }

    /// The WS lane's view of this client. One place, so a setting added to the
    /// transport reaches every subscription rather than the ones someone
    /// remembered.
    #[cfg(feature = "ws")]
    fn ws_transport(&self) -> crate::ws::WsTransport<'_> {
        crate::ws::WsTransport {
            base_url: &self.base_url,
            auth: &self.auth,
            tls: self.tls.as_ref(),
            max_decoding_message_size: self.max_decoding_message_size,
            timeout: self.timeout,
        }
    }

    /// The URL a request for `path` goes to.
    fn endpoint(&self, path: &str) -> Result<String> {
        check_base_url(&self.base_url)?;
        Ok(format!("{}{path}", self.base_url))
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let url = self.endpoint(path)?;
        canton_core::retry::run_with_retry(self.retry.as_ref(), || async {
            let mut request = self.http.get(&url).timeout(self.timeout);
            if let Some(token) = self.auth.bearer().await? {
                request = request.bearer_auth(token);
            }
            request = with_trace_context(request);
            let response = request.send().await.map_err(|e| transport_error(path, e))?;
            read_json(response, path, self.max_decoding_message_size).await
        })
        .await
    }

    async fn post<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        canton_core::retry::run_with_retry(self.retry.as_ref(), || self.post_once(path, body)).await
    }

    /// One POST, no retry. The retrying wrappers are built on this so that a
    /// submission can tell its own retries apart from its first attempt.
    async fn post_once<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let mut request = self
            .http
            .post(self.endpoint(path)?)
            .timeout(self.timeout)
            .json(body);
        if let Some(token) = self.auth.bearer().await? {
            request = request.bearer_auth(token);
        }
        request = with_trace_context(request);
        // main's structure (one-shot core under the retrying wrapper) with this
        // branch's transport classification instead of a blanket Connection.
        let response = request.send().await.map_err(|e| transport_error(path, e))?;
        read_json(response, path, self.max_decoding_message_size).await
    }

    /// One PATCH, no retry: the callers are mutations whose lost response the
    /// caller resolves by reading back, not by sending again.
    async fn patch_once<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let mut request = self
            .http
            .patch(self.endpoint(path)?)
            .timeout(self.timeout)
            .json(body);
        if let Some(token) = self.auth.bearer().await? {
            request = request.bearer_auth(token);
        }
        request = with_trace_context(request);
        let response = request.send().await.map_err(|e| transport_error(path, e))?;
        read_json(response, path, self.max_decoding_message_size).await
    }

    /// The participant's Ledger API version (`GET /v2/version`, unauthenticated).
    ///
    /// # Errors
    /// Returns an [`Error`] if the request fails or the response is malformed.
    pub async fn version(&self) -> Result<String> {
        telemetry::instrument("version", TRANSPORT_JSON, async {
            Ok(self.get::<VersionResponse>("/v2/version").await?.version)
        })
        .await
    }

    /// The current ledger end offset (`GET /v2/state/ledger-end`, authenticated).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn ledger_end(&self) -> Result<i64> {
        telemetry::instrument("ledger_end", TRANSPORT_JSON, async {
            Ok(self
                .get::<LedgerEndResponse>("/v2/state/ledger-end")
                .await?
                .offset)
        })
        .await
    }

    /// The ids of every package the participant knows (`GET /v2/packages`).
    ///
    /// The JSON twin of `canton-admin`'s `AdminClient::list_packages`,
    /// for a deployment that exposes only the JSON Ledger API. What a package
    /// *is* to the ledger — uploaded, vetted, both — is answered by
    /// [`package_status`](Self::package_status), not by presence in this list.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn list_packages(&self) -> Result<Vec<String>> {
        telemetry::instrument("list_packages", TRANSPORT_JSON, async {
            Ok(self
                .get::<PackagesResponse>("/v2/packages")
                .await?
                .package_ids)
        })
        .await
    }

    /// Whether the participant has a package registered
    /// (`GET /v2/packages/{package-id}/status`).
    ///
    /// Answers with the same [`PackageStatus`](canton_proto::com::daml::ledger::api::v2::PackageStatus)
    /// the gRPC path returns, so a caller can switch transports without
    /// re-learning the vocabulary. A status this build does not know is an
    /// [`Error::UnexpectedResponse`] rather than a silent
    /// `PACKAGE_STATUS_UNSPECIFIED`: the participant said something definite,
    /// and guessing would hide it.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRequest`] if `package_id` is empty or could not
    /// form a path segment, and an [`Error`] if authentication or the request
    /// fails or the status is not one this build knows.
    pub async fn package_status(
        &self,
        package_id: &str,
    ) -> Result<canton_proto::com::daml::ledger::api::v2::PackageStatus> {
        use canton_proto::com::daml::ledger::api::v2::PackageStatus;

        // The id becomes a path segment. A package id is a hex hash, so
        // anything that would change the path's shape is a caller mistake,
        // not something to escape and send. A backslash is on the list
        // because URL parsing reads it as `/` in an http URL: `..\..\v2\users`
        // reached `/v2/users/status`.
        if matches!(package_id, "" | "." | "..")
            || package_id
                .chars()
                .any(|c| matches!(c, '/' | '\\' | '?' | '#' | '%') || c.is_whitespace())
        {
            return Err(Error::InvalidRequest(format!(
                "package id {package_id:?} cannot form a path segment"
            )));
        }
        let path = format!("/v2/packages/{}/status", encode(package_id));
        telemetry::instrument("package_status", TRANSPORT_JSON, async {
            let status = self
                .get::<PackageStatusResponse>(&path)
                .await?
                .package_status;
            PackageStatus::from_str_name(&status).ok_or_else(|| {
                Error::UnexpectedResponse(format!(
                    "package status {status:?} is not one this build knows"
                ))
            })
        })
        .await
    }

    /// The participant's own identifier (`GET /v2/parties/participant-id`).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn participant_id(&self) -> Result<String> {
        telemetry::instrument("participant_id", TRANSPORT_JSON, async {
            Ok(self
                .get::<ParticipantIdResponse>("/v2/parties/participant-id")
                .await?
                .participant_id)
        })
        .await
    }

    /// One page of the parties the participant knows (`GET /v2/parties`).
    /// Pass the returned token to fetch the next page; `page_size` `0` uses
    /// the server default.
    ///
    /// Answers with the same [`PartyDetails`](admin::PartyDetails) the gRPC
    /// path returns. Requires `ParticipantAdmin` or an identity-provider
    /// admin, as the gRPC call does; a plain user is refused.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn list_known_parties_page(
        &self,
        page_size: i32,
        page_token: Option<String>,
    ) -> Result<(Vec<admin::PartyDetails>, Option<String>)> {
        use std::fmt::Write as _;
        let mut path = String::from("/v2/parties");
        let mut separator = '?';
        if page_size > 0 {
            // Writing to a String cannot fail.
            let _ = write!(path, "{separator}pageSize={page_size}");
            separator = '&';
        }
        if let Some(token) = page_token.as_deref().filter(|t| !t.is_empty()) {
            let _ = write!(path, "{separator}pageToken={}", encode(token));
        }
        telemetry::instrument("list_known_parties_page", TRANSPORT_JSON, async {
            let response = self.get::<ListKnownPartiesResponse>(&path).await?;
            let next = (!response.next_page_token.is_empty()).then_some(response.next_page_token);
            Ok((
                response.party_details.into_iter().map(Into::into).collect(),
                next,
            ))
        })
        .await
    }

    /// Every party the participant knows, following pagination internally
    /// (`GET /v2/parties`).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or any page request fails, and
    /// [`Error::UnexpectedResponse`] if the participant repeats a page token —
    /// the list would be a prefix that looks complete, so it fails instead.
    pub async fn list_known_parties(&self) -> Result<Vec<admin::PartyDetails>> {
        telemetry::instrument("list_known_parties", TRANSPORT_JSON, async {
            let mut all = Vec::new();
            let mut page_token: Option<String> = None;
            let mut seen = std::collections::HashSet::new();
            for page in 1.. {
                let (parties, next) = self.list_known_parties_page(0, page_token.clone()).await?;
                all.extend(parties);
                let Some(next) = next else {
                    break;
                };
                // A server that never advances the token, cycles between a
                // few, or mints a fresh one forever would have this loop run
                // until memory ran out. Stopping quietly is no better: the
                // caller would receive a prefix of the party list with nothing
                // to say it is a prefix, and "which parties exist" is a
                // question whose wrong answer looks exactly like a right one.
                // So a token seen before, or more pages than any participant
                // has, fails.
                if !seen.insert(next.clone()) {
                    return Err(Error::UnexpectedResponse(format!(
                        "the participant repeated a page token after {} parties; \
                         the list is incomplete and cannot be continued",
                        all.len()
                    )));
                }
                if page >= canton_core::MAX_LIST_PAGES {
                    return Err(Error::UnexpectedResponse(format!(
                        "the party listing did not end after {} pages and {} parties; \
                         the list is incomplete and cannot be continued",
                        canton_core::MAX_LIST_PAGES,
                        all.len()
                    )));
                }
                page_token = Some(next);
            }
            Ok(all)
        })
        .await
    }

    /// Details for specific parties (`GET /v2/parties/{party}`, the rest as
    /// `?parties=`). Unknown parties are omitted from the result rather than
    /// erroring, as over gRPC. A plain user may only ask about parties it can
    /// act or read as; anything else is refused by the participant.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRequest`] if `parties` is empty or one of them
    /// cannot form a path segment, and an [`Error`] if authentication or the
    /// request fails.
    pub async fn get_parties(&self, parties: Vec<String>) -> Result<Vec<admin::PartyDetails>> {
        use std::fmt::Write as _;
        let Some((first, rest)) = parties.split_first() else {
            return Err(Error::InvalidRequest(
                "get_parties needs at least one party".to_string(),
            ));
        };
        let mut path = format!("/v2/parties/{}", segment("party", first)?);
        for (i, party) in rest.iter().enumerate() {
            let separator = if i == 0 { '?' } else { '&' };
            // Writing to a String cannot fail.
            let _ = write!(path, "{separator}parties={}", segment("party", party)?);
        }
        telemetry::instrument("get_parties", TRANSPORT_JSON, async {
            Ok(self
                .get::<PartiesResponse>(&path)
                .await?
                .party_details
                .into_iter()
                .map(Into::into)
                .collect())
        })
        .await
    }

    /// Allocate a party (`POST /v2/parties`). `party_id_hint` suggests the
    /// local part of the id; the participant returns the actual
    /// [`PartyDetails`](admin::PartyDetails) (`party = "<hint>::<fingerprint>"`).
    ///
    /// The same call as `canton-admin`'s `allocate_party`, over JSON. For the
    /// rest of the request — synchronizer, user, annotations — see
    /// [`allocate_party_with`](Self::allocate_party_with).
    ///
    /// Requires the `ParticipantAdmin` right. Not retried: allocation is a
    /// non-idempotent topology mutation, so a transient failure surfaces to
    /// the caller rather than risking two parties.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or authorization fails, or the
    /// request fails.
    pub async fn allocate_party(&self, party_id_hint: Option<&str>) -> Result<admin::PartyDetails> {
        let mut request = AllocateParty::new();
        if let Some(hint) = party_id_hint {
            request = request.with_hint(hint);
        }
        self.allocate_party_with(&request).await
    }

    /// Allocate a party with the full request (`POST /v2/parties`).
    ///
    /// # Errors
    /// As [`allocate_party`](Self::allocate_party).
    pub async fn allocate_party_with(
        &self,
        request: &AllocateParty,
    ) -> Result<admin::PartyDetails> {
        telemetry::instrument("allocate_party", TRANSPORT_JSON, async {
            Ok(self
                .post_once::<_, PartyDetailsResponse>("/v2/parties", &request.wire())
                .await?
                .party_details
                .into())
        })
        .await
    }

    /// Update the participant-local details of a party
    /// (`PATCH /v2/parties/{party}`).
    ///
    /// `update_paths` is the field mask — which of `details` to apply, in the
    /// gRPC message's spelling: `local_metadata.annotations`, or
    /// `local_metadata` for all of it. To remove an annotation, send its key
    /// with an empty value. Carrying `resource_version` from a read makes the
    /// update conditional on nobody having changed the party since: a stale
    /// version is refused with a 409 (`CONCURRENT_PARTY_DETAILS_UPDATE_DETECTED`)
    /// the participant classifies as contention, so [`Error::is_retriable`]
    /// is true and the right move is to read again and update again.
    ///
    /// Not retried, for the reason [`allocate_party`](Self::allocate_party)
    /// gives: a lost response is resolved by reading the party back.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRequest`] if `update_paths` is empty — the
    /// participant refuses an empty mask, and this says so before the trip —
    /// or the party cannot form a path segment; an [`Error`] if authentication
    /// or authorization fails, the request fails, or the participant reports a
    /// concurrent change.
    pub async fn update_party_details(
        &self,
        details: &admin::PartyDetails,
        update_paths: &[&str],
    ) -> Result<admin::PartyDetails> {
        if update_paths.is_empty() {
            return Err(Error::InvalidRequest(
                "update_party_details needs at least one update path".to_string(),
            ));
        }
        let path = format!("/v2/parties/{}", segment("party", &details.party)?);
        let body = UpdatePartyDetailsWire {
            party_details: details.into(),
            update_mask: FieldMaskWire {
                paths: update_paths.iter().map(|p| (*p).to_string()).collect(),
            },
        };
        telemetry::instrument("update_party_details", TRANSPORT_JSON, async {
            Ok(self
                .patch_once::<_, PartyDetailsResponse>(&path, &body)
                .await?
                .party_details
                .into())
        })
        .await
    }

    /// Submit commands and wait for the resulting transaction
    /// (`POST /v2/commands/submit-and-wait-for-transaction`).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication fails, the command is rejected
    /// (surfaced as [`Error::Http`] carrying the participant's error body), or
    /// the response is malformed.
    pub async fn submit_and_wait_for_transaction(
        &self,
        commands: &JsonCommands,
    ) -> Result<JsonSubmitResponse> {
        telemetry::instrument("submit_and_wait_for_transaction", TRANSPORT_JSON, async {
            let body = json!({ "commands": commands });
            self.post("/v2/commands/submit-and-wait-for-transaction", &body)
                .await
        })
        .await
    }

    /// Submit **without waiting** (`POST /v2/commands/async/submit`): the
    /// participant accepts the command and the outcome arrives on the
    /// completion stream.
    ///
    /// The gRPC lane has had this since M1. Note what a failure here means: the
    /// command may still have committed, so reach for
    /// [`Self::submission`] rather than this method when losing the outcome is
    /// not acceptable.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication fails or the participant rejects
    /// the submission ([`Error::Http`] with its error body).
    pub async fn submit(&self, commands: &JsonCommands) -> Result<()> {
        telemetry::instrument("submit", TRANSPORT_JSON, async {
            // These two endpoints take the command set *itself* as the body,
            // where `submit-and-wait-for-transaction` takes a request object
            // wrapping it. The participant rejects the wrong one with a 400
            // naming the fields it could not find.
            // The response body is an empty object; accepting it is the answer.
            self.post_submission("/v2/commands/async/submit", commands)
                .await
        })
        .await
    }

    /// `post`, with the one rule a submission needs that a read does not: a
    /// retry the participant refuses as a duplicate means our *own* earlier
    /// attempt was accepted and its response was lost, so the command
    /// succeeded. Reporting the rejection would tell the caller their command
    /// failed when it did the opposite — which is the failure this change ID
    /// exists to prevent, and it is not the JSON lane's to have differently
    /// from gRPC.
    async fn post_submission<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let attempt = std::sync::atomic::AtomicU32::new(0);
        canton_core::retry::run_with_retry(self.retry.as_ref(), || async {
            let retry = attempt.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0;
            match self.post_once::<B, serde_json::Value>(path, body).await {
                Ok(_) => Ok(()),
                Err(error) if retry && is_duplicate_submission(&error) => {
                    tracing::debug!(
                        "submission retry was de-duplicated; the earlier attempt is the one that landed"
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })
        .await
    }

    /// Submit and wait for the completion (`POST /v2/commands/submit-and-wait`)
    /// without fetching the transaction — the update id and completion offset.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication fails or the command is rejected.
    pub async fn submit_and_wait(
        &self,
        commands: &JsonCommands,
    ) -> Result<JsonSubmitAndWaitResponse> {
        telemetry::instrument("submit_and_wait", TRANSPORT_JSON, async {
            self.post("/v2/commands/submit-and-wait", commands).await
        })
        .await
    }

    /// The create and consuming-exercise events of one contract
    /// (`POST /v2/events/events-by-contract-id`), as seen by `parties`.
    ///
    /// Returns the raw response object; a contract that has been pruned or is
    /// invisible to `parties` comes back as a `CONTRACT_EVENTS_NOT_FOUND`
    /// error rather than an empty result.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, or the
    /// contract has no events visible to `parties`.
    pub async fn events_by_contract_id(
        &self,
        contract_id: impl Into<String>,
        parties: Vec<String>,
    ) -> Result<Value> {
        telemetry::instrument("events_by_contract_id", TRANSPORT_JSON, async {
            let request = crate::request::ActiveContractsRequest::new(parties, 0);
            let body = json!({
                "contractId": contract_id.into(),
                "eventFormat": request.json_body().get("eventFormat"),
            });
            self.post("/v2/events/events-by-contract-id", &body).await
        })
        .await
    }

    /// How far the participant has pruned (`GET /v2/state/latest-pruned-offsets`),
    /// the JSON twin of [`CantonClient::latest_pruned_offsets`](crate::CantonClient::latest_pruned_offsets).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn latest_pruned_offsets(&self) -> Result<crate::PrunedOffsets> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Body {
            participant_pruned_up_to_inclusive: i64,
            all_divulged_contracts_pruned_up_to_inclusive: i64,
        }
        telemetry::instrument("latest_pruned_offsets", TRANSPORT_JSON, async {
            let body: Body = self.get("/v2/state/latest-pruned-offsets").await?;
            Ok(crate::PrunedOffsets {
                participant_pruned_up_to_inclusive: body.participant_pruned_up_to_inclusive,
                all_divulged_contracts_pruned_up_to_inclusive: body
                    .all_divulged_contracts_pruned_up_to_inclusive,
            })
        })
        .await
    }

    /// The update at `offset`, as `parties` see it
    /// (`POST /v2/updates/update-by-offset`), in the default format of
    /// [`UpdatesRequest::new`](crate::request::UpdatesRequest::new): the JSON
    /// twin of [`CantonClient::update_by_offset`](crate::CantonClient::update_by_offset).
    /// The element is raw JSON (`{"update": …}`), as [`Self::updates`] returns
    /// them. `Ok(None)` when no update at that offset is visible to `parties`.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn update_by_offset(
        &self,
        offset: i64,
        parties: Vec<String>,
    ) -> Result<Option<Value>> {
        self.update_by_offset_with(offset, &crate::request::UpdatesRequest::new(parties, 0))
            .await
    }

    /// Like [`Self::update_by_offset`], in the format an
    /// [`UpdatesRequest`](crate::request::UpdatesRequest) describes. Its
    /// offsets are not used.
    ///
    /// # Errors
    /// Returns an [`Error`] if the request names no party, or authentication or
    /// the request fails.
    pub async fn update_by_offset_with(
        &self,
        offset: i64,
        format: &crate::request::UpdatesRequest,
    ) -> Result<Option<Value>> {
        format.validate()?;
        telemetry::instrument("update_by_offset", TRANSPORT_JSON, async {
            let body = json!({
                "offset": offset,
                "updateFormat": format.json_body().get("updateFormat"),
            });
            crate::client::found(self.post("/v2/updates/update-by-offset", &body).await)
        })
        .await
    }

    /// The update with id `update_id`, as `parties` see it
    /// (`POST /v2/updates/update-by-id`): the JSON twin of
    /// [`CantonClient::update_by_id`](crate::CantonClient::update_by_id).
    /// `Ok(None)` when no update with that id is visible to `parties`.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails.
    pub async fn update_by_id(
        &self,
        update_id: impl Into<String>,
        parties: Vec<String>,
    ) -> Result<Option<Value>> {
        self.update_by_id_with(update_id, &crate::request::UpdatesRequest::new(parties, 0))
            .await
    }

    /// Like [`Self::update_by_id`], in the format an
    /// [`UpdatesRequest`](crate::request::UpdatesRequest) describes. Its
    /// offsets are not used.
    ///
    /// # Errors
    /// Returns an [`Error`] if the request names no party, or authentication or
    /// the request fails.
    pub async fn update_by_id_with(
        &self,
        update_id: impl Into<String>,
        format: &crate::request::UpdatesRequest,
    ) -> Result<Option<Value>> {
        format.validate()?;
        let update_id = update_id.into();
        telemetry::instrument("update_by_id", TRANSPORT_JSON, async {
            let body = json!({
                "updateId": update_id,
                "updateFormat": format.json_body().get("updateFormat"),
            });
            crate::client::found(self.post("/v2/updates/update-by-id", &body).await)
        })
        .await
    }

    /// Fix a submission's identity **before** sending it, returning a
    /// [`JsonSubmission`](crate::JsonSubmission) that carries its
    /// [`ChangeId`](crate::ChangeId) — the JSON lane's
    /// [`CantonClient::submission`](crate::CantonClient::submission).
    #[must_use]
    pub fn submission(&self, commands: JsonCommands) -> crate::submission::JsonSubmission {
        crate::submission::JsonSubmission::new(self.clone(), commands)
    }

    /// The active contract set snapshot at `active_at_offset`, wildcard-filtered
    /// to `parties` (`POST /v2/state/active-contracts`).
    ///
    /// This is a **bounded** read: the node caps results at
    /// `http-list-max-elements-limit` and returns [`Error::Http`] `413` past it,
    /// so pass a `limit` for large sets (or use the streaming transport).
    /// Each element is raw JSON (`{"workflowId": …, "contractEntry": …}`).
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, or the
    /// result set exceeds the node limit (`413`).
    pub async fn active_contracts(
        &self,
        parties: Vec<String>,
        active_at_offset: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Value>> {
        telemetry::instrument("active_contracts", TRANSPORT_JSON, async {
            let body = active_contracts_request(&parties, active_at_offset);
            let path = with_limit("/v2/state/active-contracts", limit);
            self.post(&path, &body).await
        })
        .await
    }

    /// Like [`Self::active_contracts`], with the full request surface of an
    /// [`ActiveContractsRequest`](crate::request::ActiveContractsRequest)
    /// (template/interface filters, created-event blobs, non-verbose records)
    /// — the same builder the gRPC lane takes.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, or the
    /// result set exceeds the node limit (`413`).
    pub async fn active_contracts_with(
        &self,
        request: &crate::request::ActiveContractsRequest,
        limit: Option<i64>,
    ) -> Result<Vec<Value>> {
        telemetry::instrument("active_contracts", TRANSPORT_JSON, async {
            let path = with_limit("/v2/state/active-contracts", limit);
            self.post(&path, &request.json_body()).await
        })
        .await
    }

    /// Updates (transactions/reassignments) for `parties` in the offset range
    /// `(begin_exclusive, end_inclusive]` (`POST /v2/updates`).
    ///
    /// A **bounded** read like [`Self::active_contracts`]: bound it with
    /// `end_inclusive` and/or `limit`, or the node returns [`Error::Http`]
    /// `413`. Each element is raw JSON (`{"update": …}`), including
    /// `OffsetCheckpoint` heartbeats.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, or the
    /// result set exceeds the node limit (`413`).
    pub async fn updates(
        &self,
        parties: Vec<String>,
        begin_exclusive: i64,
        end_inclusive: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Value>> {
        telemetry::instrument("updates", TRANSPORT_JSON, async {
            let body = updates_request(&parties, begin_exclusive, end_inclusive);
            let path = with_limit("/v2/updates", limit);
            self.post(&path, &body).await
        })
        .await
    }

    /// Like [`Self::updates`], with the full request surface of an
    /// [`UpdatesRequest`](crate::request::UpdatesRequest) (bounds, template/
    /// interface filters, transaction shape, created-event blobs, topology
    /// events, non-verbose records) — the same builder the gRPC lane takes.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, or the
    /// result set exceeds the node limit (`413`).
    pub async fn updates_with(
        &self,
        request: &crate::request::UpdatesRequest,
        limit: Option<i64>,
    ) -> Result<Vec<Value>> {
        telemetry::instrument("updates", TRANSPORT_JSON, async {
            let path = with_limit("/v2/updates", limit);
            self.post(&path, &request.json_body()).await
        })
        .await
    }

    /// Like [`Self::updates_with`], as the SDK's own
    /// [`Update`](crate::update::Update): the type
    /// [`CantonClient::updates_typed_with`](crate::CantonClient::updates_typed_with)
    /// yields too. `OffsetCheckpoint` heartbeats are dropped, as the gRPC lane
    /// drops them.
    ///
    /// # Errors
    /// Returns an [`Error`] if authentication or the request fails, the result
    /// set exceeds the node limit (`413`), or an element is malformed.
    pub async fn updates_typed_with(
        &self,
        request: &crate::request::UpdatesRequest,
        limit: Option<i64>,
    ) -> Result<Vec<crate::update::Update>> {
        let raw = self.updates_with(request, limit).await?;
        let mut updates = Vec::with_capacity(raw.len());
        for element in &raw {
            let update = crate::update::Update::from_json(element)?;
            if !matches!(update, crate::update::Update::OffsetCheckpoint(_)) {
                updates.push(update);
            }
        }
        Ok(updates)
    }
}

/// Append a `?limit=<n>` query when a limit is set.
fn with_limit(path: &str, limit: Option<i64>) -> String {
    match limit {
        Some(limit) => format!("{path}?limit={limit}"),
        None => path.to_string(),
    }
}

#[cfg(feature = "ws")]
use futures_util::StreamExt as _;

#[cfg(feature = "ws")]
impl JsonClient {
    /// Stream updates over WebSocket (feature `ws`) for `parties`, starting after
    /// `begin_exclusive`. With `end_inclusive` the stream is bounded and closes
    /// once the range is exhausted; without it the stream tails live. Each item
    /// is a raw JSON update (`{"update": …}`); `OffsetCheckpoint` heartbeats are
    /// filtered out (as in the gRPC [`CantonClient::updates`]).
    ///
    /// Unlike [`Self::updates`], this is not capped by the node's list limit. For
    /// automatic reconnection use [`Self::ws_updates_resumable`].
    ///
    /// [`CantonClient::updates`]: crate::CantonClient::updates
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on a
    /// participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_updates(
        &self,
        parties: Vec<String>,
        begin_exclusive: i64,
        end_inclusive: Option<i64>,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_updates", TRANSPORT_JSON, async move {
            let request = updates_request(&parties, begin_exclusive, end_inclusive);
            let inner = crate::ws::subscribe(&self.ws_transport(), "/v2/updates", request).await?;
            Ok(telemetry::instrument_stream(
                "ws_updates",
                TRANSPORT_JSON,
                crate::ws::filter_checkpoints(inner),
            ))
        })
        .await
    }

    /// Like [`Self::ws_updates`], with the full request surface of an
    /// [`UpdatesRequest`](crate::request::UpdatesRequest) — the same builder
    /// the gRPC lane takes (bounds, filters, shape, blobs, topology events,
    /// non-verbose records).
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on
    /// a participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_updates_with(
        &self,
        request: &crate::request::UpdatesRequest,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_updates", TRANSPORT_JSON, async move {
            let inner =
                crate::ws::subscribe(&self.ws_transport(), "/v2/updates", request.json_body())
                    .await?;
            Ok(telemetry::instrument_stream(
                "ws_updates",
                TRANSPORT_JSON,
                crate::ws::filter_checkpoints(inner),
            ))
        })
        .await
    }

    /// Stream the active contract set snapshot at `active_at_offset` over
    /// WebSocket (feature `ws`), wildcard-filtered to `parties`. The stream
    /// closes when the snapshot is fully delivered. Each item is raw JSON
    /// (`{"workflowId": …, "contractEntry": …}`).
    ///
    /// Unlike [`Self::active_contracts`], this is not capped by the node's list
    /// limit.
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on a
    /// participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_active_contracts(
        &self,
        parties: Vec<String>,
        active_at_offset: i64,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_active_contracts", TRANSPORT_JSON, async move {
            let request = active_contracts_request(&parties, active_at_offset);
            let inner =
                crate::ws::subscribe(&self.ws_transport(), "/v2/state/active-contracts", request)
                    .await?;
            Ok(telemetry::instrument_stream(
                "ws_active_contracts",
                TRANSPORT_JSON,
                inner,
            ))
        })
        .await
    }

    /// Like [`Self::ws_active_contracts`], with the full request surface of an
    /// [`ActiveContractsRequest`](crate::request::ActiveContractsRequest) —
    /// the same builder the gRPC lane takes.
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on
    /// a participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_active_contracts_with(
        &self,
        request: &crate::request::ActiveContractsRequest,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_active_contracts", TRANSPORT_JSON, async move {
            let inner = crate::ws::subscribe(
                &self.ws_transport(),
                "/v2/state/active-contracts",
                request.json_body(),
            )
            .await?;
            Ok(telemetry::instrument_stream(
                "ws_active_contracts",
                TRANSPORT_JSON,
                inner,
            ))
        })
        .await
    }

    /// Stream command completions over WebSocket (feature `ws`) for `parties`,
    /// starting after `begin_exclusive`. Each item is a raw JSON completion;
    /// `OffsetCheckpoint` heartbeats are filtered out.
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on a
    /// participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_completions(
        &self,
        parties: Vec<String>,
        begin_exclusive: i64,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_completions", TRANSPORT_JSON, async move {
            let request = completions_request(&parties, begin_exclusive);
            let inner = crate::ws::subscribe(
                &self.ws_transport(),
                "/v2/commands/command-completions",
                request,
            )
            .await?;
            Ok(telemetry::instrument_stream(
                "ws_completions",
                TRANSPORT_JSON,
                crate::ws::filter_checkpoints(inner),
            ))
        })
        .await
    }

    /// Like [`Self::ws_completions`], with the full request surface of a
    /// [`CompletionsRequest`](crate::request::CompletionsRequest) — including
    /// the submitting `user_id` to scope the stream to (the same builder the
    /// gRPC lane takes).
    ///
    /// # Errors
    /// Returns an [`Error`] if the handshake fails; the stream yields `Err` on
    /// a participant error frame or a transport failure.
    #[allow(clippy::large_futures)] // the WS handshake state is inherently large; awaited once.
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub async fn ws_completions_with(
        &self,
        request: &crate::request::CompletionsRequest,
    ) -> Result<impl futures_core::Stream<Item = Result<Value>> + Send + use<>> {
        telemetry::instrument("ws_completions", TRANSPORT_JSON, async move {
            let inner = crate::ws::subscribe(
                &self.ws_transport(),
                "/v2/commands/command-completions",
                request.json_body(),
            )
            .await?;
            Ok(telemetry::instrument_stream(
                "ws_completions",
                TRANSPORT_JSON,
                crate::ws::filter_checkpoints(inner),
            ))
        })
        .await
    }

    /// The reconnect policy for the WebSocket streams: `(max_reconnects,
    /// backoff_unit)`, taken from this client's
    /// [`RetryConfig`](canton_core::RetryConfig) when one is configured — the
    /// same derivation the gRPC client makes, so configuring retries once
    /// governs both lanes rather than only the unary one.
    #[cfg(feature = "ws")]
    fn reconnect_policy(&self) -> (u32, std::time::Duration) {
        match &self.retry {
            Some(retry) => (retry.max_attempts, retry.initial_backoff),
            None => (5, std::time::Duration::from_millis(250)),
        }
    }

    /// Like [`Self::ws_active_contracts`], but **resumable**: on a retriable
    /// disconnect it resubscribes from the last continuation token the
    /// participant sent, rather than starting the snapshot again.
    ///
    /// An ACS snapshot has no offsets to resume from — it is a position in a
    /// stream of entries, which is what `streamContinuationToken` names. The
    /// gRPC lane has had a resumable ACS read since M1; this is its counterpart,
    /// and without it a WebSocket consumer of a large snapshot had to start over
    /// on any blip.
    ///
    /// The token is only valid against the same participant, the same
    /// `active_at_offset` and the same filters — all of which are fixed for the
    /// life of this stream — and while the snapshot's offset has not been
    /// pruned.
    #[cfg(feature = "ws")]
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub fn ws_active_contracts_resumable(
        &self,
        parties: Vec<String>,
        active_at_offset: i64,
    ) -> impl futures_core::Stream<Item = Result<Value>> + Send + use<> {
        let (max_reconnects, backoff_unit) = self.reconnect_policy();
        let base_url = self.base_url.clone();
        let auth = self.auth.clone();
        let tls = self.tls.clone();
        let max_decoding_message_size = self.max_decoding_message_size;
        let timeout = self.timeout;
        async_stream::stream! {
            let mut token: Option<String> = None;
            let mut reconnects = 0u32;
            loop {
                let mut request = active_contracts_request(&parties, active_at_offset);
                if let Some(token) = &token {
                    crate::request::set(
                        &mut request,
                        "streamContinuationToken",
                        Value::String(token.clone()),
                    );
                }
                let transport = crate::ws::WsTransport {
                    base_url: &base_url,
                    auth: &auth,
                    tls: tls.as_ref(),
                    max_decoding_message_size,
                    timeout,
                };
                // What made this reconnect necessary, carried out of the inner
                // loop for the reason the gRPC streams carry it: giving up must
                // report the participant's own failure, not an error of ours.
                let cause = match crate::ws::subscribe(&transport, "/v2/state/active-contracts", request).await {
                    Ok(inner) => {
                        // Each connection is instrumented for its own life, so a
                        // subscription that dies mid-snapshot is counted rather
                        // than disappearing into the reconnect loop.
                        let inner = telemetry::instrument_stream(
                            "ws_active_contracts",
                            TRANSPORT_JSON,
                            inner,
                        );
                        tokio::pin!(inner);
                        loop {
                            match inner.next().await {
                                Some(Ok(frame)) => {
                                    if let Some(next) = frame
                                        .get("streamContinuationToken")
                                        .and_then(Value::as_str)
                                        .filter(|next| !next.is_empty())
                                    {
                                        token = Some(next.to_string());
                                    }
                                    reconnects = 0;
                                    yield Ok(frame);
                                }
                                Some(Err(err)) if err.is_retriable() => break err,
                                Some(Err(err)) => {
                                    yield Err(err);
                                    return;
                                }
                                // A bounded read: the participant closes the
                                // socket when the snapshot is delivered, and
                                // there is no token left to resume from.
                                None => return,
                            }
                        }
                    }
                    Err(err) if err.is_retriable() => err,
                    Err(err) => {
                        yield Err(err);
                        return;
                    }
                };

                reconnects += 1;
                if reconnects > max_reconnects {
                    tracing::warn!(
                        max_reconnects,
                        "ws acs stream gave up resuming; reporting the failure that caused it"
                    );
                    yield Err(cause);
                    return;
                }
                tokio::time::sleep(crate::client::reconnect_delay(backoff_unit, reconnects)).await;
            }
        }
    }

    /// Like [`Self::ws_updates`] (unbounded tail), but **resumable**: on a
    /// retriable disconnect it reconnects from the last offset it observed
    /// (tracked via `OffsetCheckpoint` heartbeats and update offsets), with a
    /// short backoff and a bounded number of consecutive reconnects. Mirrors the
    /// gRPC [`CantonClient::updates_resumable`]. Checkpoints are consumed for
    /// position tracking and not yielded.
    ///
    /// [`CantonClient::updates_resumable`]: crate::CantonClient::updates_resumable
    #[cfg_attr(docsrs, doc(cfg(feature = "ws")))]
    pub fn ws_updates_resumable(
        &self,
        parties: Vec<String>,
        begin_exclusive: i64,
    ) -> impl futures_core::Stream<Item = Result<Value>> + Send + use<> {
        let (max_reconnects, backoff_unit) = self.reconnect_policy();
        let base_url = self.base_url.clone();
        let auth = self.auth.clone();
        let tls = self.tls.clone();
        let max_decoding_message_size = self.max_decoding_message_size;
        let timeout = self.timeout;
        async_stream::stream! {
            let mut offset = begin_exclusive;
            let mut reconnects = 0u32;
            loop {
                // Unbounded tail (no end): a close means the connection dropped.
                let request = updates_request(&parties, offset, None);
                let transport = crate::ws::WsTransport {
                    base_url: &base_url,
                    auth: &auth,
                    tls: tls.as_ref(),
                    max_decoding_message_size,
                    timeout,
                };
                // `Option`, unlike the other resumable streams: here a clean
                // WS close is also a reason to reconnect, and it carries no
                // failure to report. Everything else does.
                let cause = match crate::ws::subscribe(&transport, "/v2/updates", request).await {
                    Ok(inner) => {
                        let inner =
                            telemetry::instrument_stream("ws_updates", TRANSPORT_JSON, inner);
                        tokio::pin!(inner);
                        loop {
                            match inner.next().await {
                                Some(Ok(frame)) => {
                                    if let Some(o) = crate::ws::update_offset(&frame) {
                                        offset = o;
                                    }
                                    reconnects = 0;
                                    if !crate::ws::is_offset_checkpoint(&frame) {
                                        yield Ok(frame);
                                    }
                                }
                                Some(Err(err)) if err.is_retriable() => break Some(err),
                                Some(Err(err)) => {
                                    yield Err(err);
                                    return;
                                }
                                None => break None, // WS closed → reconnect from `offset`
                            }
                        }
                    }
                    Err(err) if err.is_retriable() => Some(err),
                    Err(err) => {
                        yield Err(err);
                        return;
                    }
                };

                reconnects += 1;
                if reconnects > max_reconnects {
                    tracing::warn!(
                        max_reconnects,
                        offset,
                        "ws update stream gave up resuming; reporting the failure that caused it"
                    );
                    // No cause means the participant kept closing the socket
                    // cleanly and the stream never got anywhere — which is not
                    // a participant error, so it is described as what it is.
                    yield Err(cause.unwrap_or_else(|| Error::UnexpectedResponse(format!(
                        "ws update stream was closed and reopened {max_reconnects} times \
                         without delivering an update"
                    ))));
                    return;
                }
                tokio::time::sleep(crate::client::reconnect_delay(backoff_unit, reconnects)).await;
            }
        }
    }
}

/// Classify a failure to *send* a JSON request.
///
/// This sits inside [`canton_core::retry::run_with_retry`], which loops while
/// `is_retriable()` — and `Error::Connection` always is. Reporting every
/// transport failure that way meant an unverifiable certificate, a malformed
/// URL and a redirect loop each ran the full retry schedule and then reported
/// `error sending request for url (…)`, with the word *certificate* left in the
/// source chain nobody read.
fn transport_error(path: &str, e: reqwest::Error) -> Error {
    let (timeout, unsendable, undecodable) = (
        e.is_timeout(),
        e.is_builder() || e.is_redirect(),
        e.is_decode(),
    );
    // The URL goes into the message, redacted, and not into the text the
    // certificate verdict below is read off: a host with "certificate" in it
    // would otherwise decide it.
    let path = e.url().map_or_else(
        || path.to_string(),
        |url| canton_core::redact_url(url.as_str()).into_owned(),
    );
    let detail = canton_core::chain(&e.without_url());
    if timeout {
        return Error::Timeout;
    }
    if unsendable {
        return Error::InvalidRequest(format!("the request to {path} could not be made: {detail}"));
    }
    if undecodable {
        return Error::UnexpectedResponse(format!(
            "{path} returned a body this cannot read: {detail}"
        ));
    }
    // A TLS failure arrives as a connect error, indistinguishable by type from
    // a refused connection — reqwest exposes no typed TLS error — so the chain
    // is the only place it shows. Permanent, so not retriable.
    if detail.to_ascii_lowercase().contains("certificate") {
        return Error::InvalidRequest(format!(
            "the certificate presented for {path} could not be verified: {detail}"
        ));
    }
    Error::Connection(format!("json request to {path} failed: {detail}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A path argument that URL parsing would resolve away is refused before
    /// anything is sent: `..` as a party asked for every party, and as a
    /// package id for another endpoint.
    #[tokio::test]
    async fn a_dot_or_empty_path_segment_is_refused_before_sending() {
        let client = JsonClient::new("http://127.0.0.1:1");
        for value in ["..", ".", ""] {
            let error = client
                .get_parties(vec![value.to_string()])
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{value:?}: {error:?}"
            );
            let error = client.package_status(value).await.unwrap_err();
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{value:?}: {error:?}"
            );
        }
    }

    /// URL parsing reads a backslash as `/` in an http URL, so a package id
    /// of `..\..\v2\users` asked for `/v2/users/status`.
    #[tokio::test]
    async fn a_package_id_with_a_backslash_is_refused_before_sending() {
        let client = JsonClient::new("http://127.0.0.1:1");
        for id in [r"..\..\v2\users", r"abc\def"] {
            let error = client.package_status(id).await.unwrap_err();
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{id:?}: {error:?}"
            );
        }
    }

    /// A real failed request: reqwest prints the URL into its own message,
    /// and "certificate" in a host is not a certificate failure. The message
    /// still names the participant, redacted.
    #[tokio::test]
    async fn a_refused_connection_is_retriable_whatever_the_url_spells() {
        let failed = reqwest::Client::new()
            .get("http://user:secret@127.0.0.1:1/certificate-proxy/v2/version")
            .send()
            .await
            .expect_err("nothing listens there");
        let error = transport_error("/v2/version", failed);
        assert!(matches!(error, Error::Connection(_)), "{error:?}");
        assert!(error.is_retriable(), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("127.0.0.1:1/certificate-proxy/v2/version"),
            "{message}"
        );
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn updates_request_matches_grpc_and_includes_reassignments() {
        let parties = vec!["alice::1".to_string()];
        let body = updates_request(&parties, 10, Some(20));
        assert_eq!(body["beginExclusive"], 10);
        assert_eq!(body["endInclusive"], 20);
        let fmt = &body["updateFormat"];
        // Both sub-formats present — same event set as the gRPC lane, which sets
        // include_transactions AND include_reassignments.
        assert!(fmt["includeTransactions"].is_object(), "{body}");
        assert!(
            fmt["includeReassignments"].is_object(),
            "reassignments must be requested, or the JSON lane drops them: {body}"
        );
        assert_eq!(
            fmt["includeTransactions"]["transactionShape"],
            "TRANSACTION_SHAPE_LEDGER_EFFECTS"
        );
    }

    #[test]
    fn commands_serialize_to_the_json_api_shape() {
        let commands = JsonCommands::new(vec!["alice::1".to_string()])
            .with_command_id("cmd-1")
            .add_create("pkg:Mod:Ent", json!({ "owner": "alice::1" }));
        let value = serde_json::to_value(&commands).unwrap();

        assert_eq!(value["commandId"], "cmd-1");
        assert_eq!(value["actAs"][0], "alice::1");
        // Tagged CreateCommand with a Daml-LF-JSON record argument.
        assert_eq!(
            value["commands"][0]["CreateCommand"]["templateId"],
            "pkg:Mod:Ent"
        );
        assert_eq!(
            value["commands"][0]["CreateCommand"]["createArguments"]["owner"],
            "alice::1"
        );
        // Optional fields are omitted, not null.
        assert!(value.get("userId").is_none());
        assert!(value.get("readAs").is_none());
    }

    #[test]
    fn all_command_options_serialize_to_camel_case() {
        let commands = JsonCommands::new(vec!["alice::1".to_string()])
            .with_command_id("cmd-1")
            .with_user_id("user-1")
            .with_read_as(vec!["bob::2".to_string()])
            .with_workflow_id("wf-1")
            .with_synchronizer_id("sync-1")
            .with_submission_id("sub-1")
            .add_disclosed_contract(json!({ "contractId": "c9", "createdEventBlob": "AQI=" }))
            .with_package_id_selection_preference(vec!["pkg-9".to_string()])
            .with_deduplication_period(
                json!({ "DeduplicationDuration": { "value": { "duration": "30s" } } }),
            )
            .with_min_ledger_time_rel(json!("5s"))
            .add_create("pkg:Mod:Ent", json!({ "owner": "alice::1" }))
            .add_command(json!({ "ExerciseCommand": { "contractId": "c1" } }));
        let value = serde_json::to_value(&commands).unwrap();

        assert_eq!(value["userId"], "user-1");
        assert_eq!(value["readAs"][0], "bob::2");
        assert_eq!(value["workflowId"], "wf-1");
        assert_eq!(value["synchronizerId"], "sync-1");
        assert_eq!(value["submissionId"], "sub-1");
        assert_eq!(value["disclosedContracts"][0]["contractId"], "c9");
        assert_eq!(value["packageIdSelectionPreference"][0], "pkg-9");
        assert_eq!(
            value["deduplicationPeriod"]["DeduplicationDuration"]["value"]["duration"],
            "30s"
        );
        assert_eq!(value["minLedgerTimeRel"], "5s");
        assert!(value.get("minLedgerTimeAbs").is_none());
        // Both the convenience create and the raw command are present, in order.
        assert!(value["commands"][0]["CreateCommand"].is_object());
        assert_eq!(value["commands"][1]["ExerciseCommand"]["contractId"], "c1");
    }

    #[test]
    fn wildcard_event_format_filters_each_party() {
        let format = &active_contracts_request(&["alice::1".to_string(), "bob::2".to_string()], 0)
            ["eventFormat"];
        assert_eq!(format["verbose"], true);
        assert!(format["filtersByParty"]["alice::1"]["cumulative"][0]["identifierFilter"]
            ["WildcardFilter"]
            .is_object());
        assert!(format["filtersByParty"]["bob::2"].is_object());
    }

    #[test]
    fn with_limit_appends_only_when_set() {
        assert_eq!(with_limit("/v2/updates", None), "/v2/updates");
        assert_eq!(with_limit("/v2/updates", Some(5)), "/v2/updates?limit=5");
    }

    /// A participant that accepts the connection and then says nothing is the
    /// case no status code covers, and `reqwest` waits for it forever unless
    /// told not to. The gRPC lane has bounded this at 30s since M1; this one
    /// had no bound and no knob.
    ///
    /// The listener here accepts and never answers, which is the only way to
    /// tell a timeout that works from a request that happened to be fast.
    #[tokio::test]
    async fn a_request_to_a_silent_participant_gives_up_instead_of_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Hold every accepted connection open, answering nothing.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        let client = JsonClient::new(format!("http://{addr}"))
            .with_timeout(std::time::Duration::from_millis(250));

        // The outer bound is what makes this a test rather than a hang: with no
        // per-request timeout the call never returns at all, and a CI job that
        // stops responding says less than one that fails.
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.version()).await;
        let Ok(result) = outcome else {
            panic!("the request never returned — the per-request timeout is not being applied");
        };

        let error = result.unwrap_err();
        assert!(
            error.is_retriable(),
            "a timeout is transient and should be retriable: {error}"
        );

        // And the default is a real bound, not `None` dressed up as one.
        assert_eq!(
            JsonClient::new("http://localhost:3975").timeout,
            DEFAULT_TIMEOUT
        );
    }

    /// A client is the thing a caller is most likely to put in a `tracing`
    /// field or a `{:?}`, and its base URL is the one place a credential can
    /// hide in plain sight. `Config` has redacted its endpoint since the
    /// mutual-TLS fix; this type held the same secret behind a derived `Debug`.
    #[test]
    fn debug_does_not_print_credentials_carried_in_the_base_url() {
        let secret = "s3cr3t-p@ssw0rd";
        let client = JsonClient::new(format!("https://svc-account:{secret}@ledger.example:3975"))
            .with_token("eyJhbGciOiJSUzI1NiJ9.PAYLOAD.SIG");
        let rendered = format!("{client:?}");

        assert!(
            !rendered.contains(secret),
            "leaked the password: {rendered}"
        );
        assert!(
            !rendered.contains("svc-account"),
            "leaked the user: {rendered}"
        );
        assert!(
            !rendered.contains("PAYLOAD"),
            "leaked the token: {rendered}"
        );
        // Still useful: the host has to survive, or the output tells a reader
        // nothing about which participant this client talks to.
        assert!(
            rendered.contains("ledger.example:3975"),
            "should keep the host: {rendered}"
        );
    }

    /// The WS lane must not silently inherit `tungstenite`'s ceiling: 64 MiB
    /// per message and 16 MiB per *frame*, neither of them anything the caller
    /// asked for. A JSON client carries the same limit the gRPC one does, and
    /// raising it is the caller's to do.
    #[test]
    fn the_ws_lane_starts_at_the_sdk_size_limit_not_tungstenites() {
        let client = JsonClient::new("http://localhost:3975");
        assert_eq!(
            client.max_decoding_message_size,
            canton_core::DEFAULT_MAX_DECODING_MESSAGE_SIZE,
        );
        // Well clear of both tungstenite defaults, which is the whole point.
        assert!(client.max_decoding_message_size > 64 << 20);

        let raised = client.with_max_decoding_message_size(256 << 20);
        assert_eq!(raised.max_decoding_message_size, 256 << 20);
    }

    #[test]
    fn command_id_defaults_to_a_generated_uuid() {
        let commands = JsonCommands::new(vec!["alice::1".to_string()]);
        let value = serde_json::to_value(&commands).unwrap();
        let id = value["commandId"].as_str().unwrap();
        assert!(id.starts_with("sdk-"), "got {id}");
        assert!(id.len() > 10, "expected a uuid suffix, got {id}");
    }

    #[test]
    fn with_tls_threads_a_ca_and_client_identity() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = ck.cert.pem().into_bytes();
        let key_pem = ck.key_pair.serialize_pem().into_bytes();

        // A valid CA + client identity (mTLS) builds an HTTPS client.
        let tls = canton_core::TlsConfig::new()
            .with_ca_certificate(cert_pem.clone())
            .with_client_identity(cert_pem, key_pem);
        assert!(
            JsonClient::new("https://localhost:3975")
                .with_token("t")
                .with_tls(&tls)
                .is_ok()
        );

        // A malformed client-identity PEM is rejected as an InvalidRequest.
        let bad = canton_core::TlsConfig::new()
            .with_client_identity(b"not a pem".to_vec(), b"nor this".to_vec());
        assert!(matches!(
            JsonClient::new("https://localhost:3975").with_tls(&bad),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[test]
    fn with_tls_upgrades_an_http_base_url_to_https() {
        // The security bug: `with_tls` on an http:// base URL would otherwise
        // send plaintext HTTP (certs unused) and open a ws:// socket. The scheme
        // must become https so both the reqwest and WebSocket lanes use TLS.
        let client = JsonClient::new("http://localhost:3975")
            .with_tls(&canton_core::TlsConfig::new())
            .unwrap();
        assert_eq!(client.base_url, "https://localhost:3975");

        // Already-https is left untouched, and the check is case-insensitive.
        assert_eq!(
            upgrade_base_url_for_tls("https://host:443"),
            "https://host:443"
        );
        assert_eq!(
            upgrade_base_url_for_tls("HTTP://host:80"),
            "https://host:80"
        );
        // Without TLS, plain http is preserved (no normalisation on `new`).
        assert_eq!(
            JsonClient::new("http://localhost:3975").base_url,
            "http://localhost:3975"
        );
        // A ws:// base becomes wss:// for the same reason.
        assert_eq!(upgrade_base_url_for_tls("WS://host:9"), "wss://host:9");
    }

    /// Bases the `http://` rewrite does not recognise, but URL parsing reads
    /// as `http://host`. With TLS configured, each went out in plaintext with
    /// the bearer token; now nothing reaches the listener at all.
    #[tokio::test]
    async fn with_tls_never_sends_a_request_in_plaintext() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        for base in [
            format!("http:/127.0.0.1:{port}"),
            format!("http:127.0.0.1:{port}"),
            format!("ht\ttp://127.0.0.1:{port}"),
            format!(r"http:\\127.0.0.1:{port}"),
            format!("ws://127.0.0.1:{port}"),
        ] {
            let client = JsonClient::new(&base)
                .with_token("token")
                .with_timeout(std::time::Duration::from_millis(500))
                .with_tls(&canton_core::TlsConfig::new())
                .unwrap();
            assert!(client.version().await.is_err(), "{base:?}");
            #[cfg(feature = "ws")]
            assert!(
                Box::pin(client.ws_updates(vec![], 0, None)).await.is_err(),
                "{base:?}"
            );
        }
        // A connection may open (`ws://` now becomes `wss://`), but only
        // with a TLS record, never with an HTTP request line.
        while let Ok((mut socket, _)) = listener.accept() {
            use std::io::Read as _;
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            let mut first = [0_u8; 1];
            if socket.read_exact(&mut first).is_ok() {
                assert_eq!(first[0], 0x16, "a plaintext request reached the listener");
            }
        }
    }

    /// A query or a fragment on the base URL is refused before anything is
    /// sent: the path would be appended inside the query, or dropped.
    #[tokio::test]
    async fn a_base_url_with_a_query_or_a_fragment_is_refused() {
        for base in [
            "http://127.0.0.1:1/ledger?tenant=a",
            "http://127.0.0.1:1/ledger#x",
        ] {
            let error = JsonClient::new(base).version().await.unwrap_err();
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{base}: {error:?}"
            );
        }
    }

    /// Whitespace around the base URL and a trailing backslash, which URL
    /// parsing reads as a slash, are trimmed like a trailing slash.
    #[test]
    fn the_base_url_is_trimmed() {
        assert_eq!(JsonClient::new(" http://h:1/ ").base_url, "http://h:1");
        assert_eq!(
            JsonClient::new(r"http://h:1/api\").base_url,
            "http://h:1/api"
        );
    }
}
