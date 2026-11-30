//! WebSocket streaming for the JSON transport (feature `ws`).
//!
//! Canton's JSON Ledger API streams over WebSocket. The client opens a socket
//! (bearer auth in an `Authorization` header, plus the required `daml.ws.auth`
//! subprotocol), sends exactly one subscription frame — the same JSON as the
//! equivalent HTTP `POST` body — then receives response frames. A bounded
//! request completes with a normal WS close (end-of-stream); a `JsCantonError`
//! frame ends the stream with `Err`.

use canton_core::{Auth, Error, Result, TlsConfig};
use futures_core::Stream;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::Value;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::ClientRequestBuilder;
use tokio_tungstenite::tungstenite::http::Uri;

/// The subprotocol Canton requires on the JSON-API WebSocket handshake.
const WS_SUBPROTOCOL: &str = "daml.ws.auth";

/// The rustls crypto provider a `wss` handshake runs on: the one the
/// application installed for the process, and `ring` when it installed none.
///
/// Named explicitly because `rustls::ClientConfig::builder()` cannot be relied
/// on to pick one. It reads the provider off rustls's own crate features, and
/// panics when both `ring` and `aws-lc-rs` are compiled in and none is
/// installed. This SDK enables only `ring`, but `aws-lc-rs` is a rustls
/// default feature, so any other dependency of the application can add it.
fn crypto_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(rustls::crypto::ring::default_provider()))
}

/// Build the TLS connector for the WS handshake from the shared [`TlsConfig`]:
/// a custom CA (server-side TLS against a private/self-signed server) and/or a
/// client identity (mutual TLS), and the platform's native roots when no CA is
/// given.
///
/// `secure` says the URL is `wss`. A `wss` handshake always gets a connector,
/// also when the caller configured no TLS: left without one, tungstenite
/// builds its own with `rustls::ClientConfig::builder()`, which panics in a
/// process that has two rustls crypto providers compiled in and none
/// installed (see [`crypto_provider`]). Only a plain `ws` URL with no TLS
/// configured gets `None`, since there is no TLS to set up.
pub(crate) fn build_connector(tls: Option<&TlsConfig>, secure: bool) -> Result<Option<Connector>> {
    use rustls_pki_types::pem::PemObject as _;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};

    if tls.is_none() && !secure {
        return Ok(None);
    }
    let ca = tls.and_then(|tls| tls.ca_certificate_pem.as_ref());
    let identity = tls.and_then(|tls| tls.client_identity_pem.as_ref());

    // Root store: the custom CA when given, else the platform's native roots.
    let mut roots = rustls::RootCertStore::empty();
    if let Some(ca) = ca {
        for cert in CertificateDer::pem_slice_iter(ca) {
            let cert =
                cert.map_err(|e| Error::InvalidRequest(format!("invalid CA certificate: {e}")))?;
            roots
                .add(cert)
                .map_err(|e| Error::InvalidRequest(format!("rejected CA certificate: {e}")))?;
        }
        if roots.is_empty() {
            return Err(Error::InvalidRequest(
                "the CA PEM contained no certificates".to_string(),
            ));
        }
    } else {
        // Best-effort like tungstenite's own default: unloadable individual
        // certs are skipped.
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        // With none at all every handshake would fail as an unknown issuer,
        // which names the server for what is missing here.
        if roots.is_empty() {
            return Err(Error::InvalidRequest(
                "no native root certificates were found, so a wss connection could not be \
                 verified; give a CA with TlsConfig::with_ca_certificate"
                    .to_string(),
            ));
        }
    }

    let builder = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::InvalidRequest(format!("tls protocol setup failed: {e}")))?
        .with_root_certificates(roots);

    let config = match identity {
        Some((cert_pem, key_pem)) => {
            let certs = CertificateDer::pem_slice_iter(cert_pem)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::InvalidRequest(format!("invalid client certificate: {e}")))?;
            let key = PrivateKeyDer::from_pem_slice(key_pem)
                .map_err(|e| Error::InvalidRequest(format!("invalid client key: {e}")))?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| Error::InvalidRequest(format!("invalid client identity: {e}")))?
        }
        None => builder.with_no_client_auth(),
    };

    Ok(Some(Connector::Rustls(std::sync::Arc::new(config))))
}

/// Rewrite an `http(s)` base URL to its `ws(s)` form. The scheme is matched
/// case-insensitively, as the HTTP lane matches it.
fn ws_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let rest = |scheme: &str| {
        base.get(..scheme.len())
            .filter(|s| s.eq_ignore_ascii_case(scheme))
            .map(|_| base.get(scheme.len()..).unwrap_or_default())
    };
    let base = if let Some(rest) = rest("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = rest("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{base}{path}")
}

/// True if `url` is a `wss://` URL.
fn is_wss(url: &str) -> bool {
    url.get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("wss://"))
}

/// True if a frame is a `JsCantonError` rather than a success payload. Success
/// frames (`{"update": …}` / `{"contractEntry": …}`) never carry `errorCategory`.
fn is_error_frame(value: &Value) -> bool {
    value.get("errorCategory").is_some() && value.get("code").is_some()
}

/// Map a `JsCantonError` frame to an [`Error`].
///
/// The frame is the same error object the JSON API returns as an HTTP error
/// body (`code`/`cause`/`errorCategory`/`retryInfo`/…), so it is surfaced as
/// [`Error::Http`] with the gRPC code's canonical HTTP status: that routes it
/// through the category-first retry classification
/// ([`Error::is_retriable`]/[`Error::category`]/[`Error::retry_delay`]),
/// which the resumable WS stream relies on to reconnect on transient errors.
fn error_frame(value: &Value) -> Error {
    let status = value
        .get("grpcCodeValue")
        .and_then(Value::as_i64)
        .map_or(500, grpc_code_to_http_status);
    Error::http(status, value.to_string())
}

/// The canonical HTTP status for a gRPC code (the google.rpc code mapping).
fn grpc_code_to_http_status(code: i64) -> u16 {
    match code {
        0 => 200,          // OK (never an error frame)
        1 => 499,          // CANCELLED
        3 | 9 | 11 => 400, // INVALID_ARGUMENT, FAILED_PRECONDITION, OUT_OF_RANGE
        4 => 504,          // DEADLINE_EXCEEDED
        5 => 404,          // NOT_FOUND
        6 | 10 => 409,     // ALREADY_EXISTS, ABORTED
        7 => 403,          // PERMISSION_DENIED
        8 => 429,          // RESOURCE_EXHAUSTED
        12 => 501,         // UNIMPLEMENTED
        14 => 503,         // UNAVAILABLE
        16 => 401,         // UNAUTHENTICATED
        _ => 500,          // UNKNOWN, INTERNAL, DATA_LOSS, unrecognized
    }
}

/// The ledger offset carried by an update frame (transaction / reassignment /
/// topology / checkpoint), for resumable-stream position tracking. Every tag
/// wraps its payload as `{"<Tag>": {"value": {"offset": N}}}`.
pub(crate) fn update_offset(value: &Value) -> Option<i64> {
    value
        .get("update")?
        .as_object()?
        .values()
        .next()?
        .get("value")?
        .get("offset")?
        .as_i64()
}

/// True if a frame is an `OffsetCheckpoint` heartbeat (in either the update or
/// completion envelope) rather than a real update/completion.
pub(crate) fn is_offset_checkpoint(value: &Value) -> bool {
    ["update", "completionResponse"].iter().any(|key| {
        value
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|obj| obj.contains_key("OffsetCheckpoint"))
    })
}

/// The completion object inside a WS completion frame, if the frame is one.
///
/// The envelope is `{"completionResponse": {"Completion": {"value": {…}}}}`;
/// an `OffsetCheckpoint` frame has no completion to return.
pub(crate) fn completion_value(frame: &Value) -> Option<&Value> {
    frame
        .get("completionResponse")?
        .get("Completion")?
        .get("value")
}

/// Drop `OffsetCheckpoint` heartbeat frames from a stream (matching the gRPC
/// client's `updates`/`completions`, which surface only real items).
pub(crate) fn filter_checkpoints(
    inner: impl Stream<Item = Result<Value>> + Send,
) -> impl Stream<Item = Result<Value>> + Send {
    async_stream::try_stream! {
        tokio::pin!(inner);
        while let Some(item) = inner.next().await {
            let frame = item?;
            if !is_offset_checkpoint(&frame) {
                yield frame;
            }
        }
    }
}

/// Everything the WS lane takes from its [`JsonClient`], gathered into one
/// value.
///
/// These used to be positional arguments to [`subscribe`]. Adding the fifth
/// meant editing seven call sites, one of which — the reconnecting stream —
/// builds its arguments from clones inside an async block and was only caught
/// because the parameter was mandatory. A struct makes the next setting one
/// edit instead of seven.
///
/// [`JsonClient`]: crate::JsonClient
pub(crate) struct WsTransport<'a> {
    /// The HTTP(S) base URL; rewritten to `ws(s)` per request.
    pub base_url: &'a str,
    /// Bearer credentials for the handshake.
    pub auth: &'a Auth,
    /// TLS material for a `wss` handshake.
    pub tls: Option<&'a TlsConfig>,
    /// The ceiling on an incoming message *and* a single frame.
    pub max_decoding_message_size: usize,
    /// How long the handshake may take before it is abandoned.
    pub timeout: std::time::Duration,
}

/// Open a WS subscription at `path` with `request` as the single subscription
/// frame, and yield each response frame as JSON.
///
/// # Errors
/// Returns an [`Error`] if the URL is invalid, auth fails, or the handshake
/// fails or times out. The returned stream yields `Err` on a participant error
/// frame or a transport failure.
pub(crate) async fn subscribe(
    transport: &WsTransport<'_>,
    path: &str,
    request: Value,
) -> Result<impl Stream<Item = Result<Value>> + Send + use<>> {
    let &WsTransport {
        base_url,
        auth,
        tls,
        max_decoding_message_size,
        timeout,
    } = transport;

    crate::json::check_base_url(base_url)?;
    let url = ws_url(base_url, path);
    // tungstenite picks TLS by the scheme and ignores the connector on a
    // `ws://` URL, so with TLS configured anything else would open a
    // plaintext socket carrying the bearer token.
    if tls.is_some() && !is_wss(&url) {
        return Err(Error::InvalidRequest(format!(
            "TLS is configured but the WebSocket URL {} is not wss://",
            canton_core::redact_url(&url)
        )));
    }
    let uri: Uri = url.parse().map_err(|e| {
        Error::InvalidRequest(format!(
            "invalid ws url {}: {e}",
            canton_core::redact_url(&url)
        ))
    })?;

    let mut builder = ClientRequestBuilder::new(uri).with_sub_protocol(WS_SUBPROTOCOL);
    if let Some(token) = auth.bearer().await? {
        builder = builder.with_header("Authorization", format!("Bearer {token}"));
    }
    // The upgrade request is the only request a WebSocket stream makes, so it
    // is the only place trace context can be attached. Without this the whole
    // streaming JSON lane sat outside the caller's trace, while every unary
    // request on either transport joined it.
    #[cfg(feature = "otel")]
    {
        let mut headers = http::HeaderMap::new();
        canton_core::telemetry::otel::inject_trace_context(&mut headers);
        for (name, value) in &headers {
            if let Ok(value) = value.to_str() {
                builder = builder.with_header(name.as_str(), value);
            }
        }
    }

    // Left to its own defaults tungstenite caps an incoming message at 64 MiB
    // and a single frame at 16 MiB — a ceiling on ledger data that the caller
    // never chose and, until now, could not raise. Both come from the client's
    // configured size so the frame limit, which a large update meets first, is
    // never the tighter of the two.
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(max_decoding_message_size))
        .max_frame_size(Some(max_decoding_message_size));

    let connector = build_connector(tls, is_wss(&url))?;
    // The handshake is bounded for the same reason the HTTP lane's requests
    // are: a participant that accepts the socket and never completes the
    // upgrade would otherwise hold the caller's task open indefinitely, and
    // tungstenite imposes no deadline of its own. Only the handshake — the
    // stream that follows is a live tail with no deadline to speak of.
    let connect = tokio_tungstenite::connect_async_tls_with_config(
        builder,
        Some(ws_config),
        false,
        connector,
    );
    let (mut socket, _response) = tokio::time::timeout(timeout, connect)
        .await
        .map_err(|_| {
            Error::Connection(format!(
                "ws handshake with {} did not complete within {timeout:?}",
                canton_core::redact_url(&url)
            ))
        })?
        .map_err(|e| {
            Error::Connection(format!(
                "ws connect to {} failed: {e}",
                canton_core::redact_url(&url)
            ))
        })?;

    // A single subscription frame (same JSON as the equivalent HTTP POST body).
    socket
        .send(Message::text(request.to_string()))
        .await
        .map_err(|e| {
            Error::Connection(format!(
                "ws send to {} failed: {e}",
                canton_core::redact_url(&url)
            ))
        })?;

    Ok(async_stream::try_stream! {
        while let Some(message) = socket.next().await {
            let message = message.map_err(|e| Error::Connection(format!("ws recv failed: {e}")))?;
            match message {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(text.as_str()).map_err(Error::from)?;
                    if is_error_frame(&value) {
                        Err(error_frame(&value))?;
                    }
                    yield value;
                }
                // A normal close ends the stream (bounded requests close when done).
                Message::Close(_) => break,
                _ => {} // ping / pong / binary / raw frame — ignore
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_rewrites_the_scheme() {
        assert_eq!(
            ws_url("http://localhost:3975", "/v2/updates"),
            "ws://localhost:3975/v2/updates"
        );
        assert_eq!(
            ws_url("https://host/", "/v2/state/active-contracts"),
            "wss://host/v2/state/active-contracts"
        );
        // An already-ws(s) or unknown scheme passes through unchanged.
        assert_eq!(ws_url("ws://host:9", "/p"), "ws://host:9/p");
        // The scheme is matched as the HTTP lane matches it.
        assert_eq!(ws_url("HTTPS://host", "/p"), "wss://host/p");
        assert_eq!(ws_url("Http://host", "/p"), "ws://host/p");
    }

    #[test]
    fn error_frames_are_distinguished_from_success() {
        let error = serde_json::json!({
            "code": "JSON_API_X", "cause": "boom", "errorCategory": 7, "grpcCodeValue": 7
        });
        assert!(is_error_frame(&error));
        match error_frame(&error) {
            Error::Http { status, body, .. } => {
                assert_eq!(status, 403, "PERMISSION_DENIED maps to 403");
                assert!(body.contains("JSON_API_X"));
            }
            other => panic!("expected Http, got {other:?}"),
        }

        let success = serde_json::json!({ "update": { "Transaction": {} } });
        assert!(!is_error_frame(&success));
    }

    // The whole point of the Http mapping: a transient participant error in a
    // WS frame must classify as retriable via its category (so the resumable
    // stream reconnects), and a terminal one must not — regardless of what
    // the synthesized HTTP status alone would say.
    #[test]
    fn error_frames_classify_by_canton_category() {
        // Category 1 (transient) on PERMISSION_DENIED-ish mapping: retriable.
        let transient = serde_json::json!({
            "code": "SEQUENCER_OVERLOADED", "cause": "backpressure",
            "errorCategory": 1, "grpcCodeValue": 10, "retryInfo": "1 second"
        });
        let err = error_frame(&transient);
        assert!(err.is_retriable());
        assert_eq!(err.retry_delay(), Some(std::time::Duration::from_secs(1)));

        // Category 8 (invalid independent of state) on a 5xx-mapping code:
        // not retriable — the category wins over the synthesized status.
        let terminal = serde_json::json!({
            "code": "BAD_FORMAT", "cause": "malformed",
            "errorCategory": 8, "grpcCodeValue": 13
        });
        assert!(!error_frame(&terminal).is_retriable());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn build_connector_honours_the_tls_config() {
        // A plain `ws` URL and no TLS config: nothing to set up.
        assert!(build_connector(None, false).unwrap().is_none());

        // A `wss` URL and no TLS config: still this client's connector, over
        // the native roots, and never tungstenite's own, which is built with
        // `ClientConfig::builder()` and panics when the application compiles
        // in two rustls crypto providers and installs neither. A host with no
        // root certificates at all is told so instead.
        match build_connector(None, true) {
            Ok(connector) => assert!(matches!(connector, Some(Connector::Rustls(_)))),
            Err(error) => assert!(
                error.to_string().contains("no native root certificates"),
                "{error:?}"
            ),
        }

        // Custom CA + client identity (mTLS) → a rustls connector.
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = ck.cert.pem().into_bytes();
        let key_pem = ck.key_pair.serialize_pem().into_bytes();
        let tls = TlsConfig::new()
            .with_ca_certificate(cert_pem.clone())
            .with_client_identity(cert_pem, key_pem);
        assert!(matches!(
            build_connector(Some(&tls), true).unwrap(),
            Some(Connector::Rustls(_))
        ));

        // A CA PEM with no certificates is rejected, not silently trusted.
        let empty_ca = TlsConfig::new().with_ca_certificate(b"not a pem".to_vec());
        assert!(matches!(
            build_connector(Some(&empty_ca), true),
            Err(Error::InvalidRequest(_))
        ));

        // A garbage client key is rejected as an InvalidRequest.
        let ck2 = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let bad_identity = TlsConfig::new()
            .with_client_identity(ck2.cert.pem().into_bytes(), b"not a key".to_vec());
        assert!(matches!(
            build_connector(Some(&bad_identity), true),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[test]
    fn update_offset_reads_any_tag() {
        let tx = serde_json::json!({ "update": { "Transaction": { "value": { "offset": 42 } } } });
        assert_eq!(update_offset(&tx), Some(42));
        let cp =
            serde_json::json!({ "update": { "OffsetCheckpoint": { "value": { "offset": 7 } } } });
        assert_eq!(update_offset(&cp), Some(7));
        let acs = serde_json::json!({ "contractEntry": {} });
        assert_eq!(update_offset(&acs), None);
    }

    #[test]
    fn offset_checkpoints_are_recognized_in_both_envelopes() {
        let update_cp = serde_json::json!({ "update": { "OffsetCheckpoint": { "value": {} } } });
        let completion_cp =
            serde_json::json!({ "completionResponse": { "OffsetCheckpoint": { "value": {} } } });
        let real = serde_json::json!({ "update": { "Transaction": { "value": {} } } });
        assert!(is_offset_checkpoint(&update_cp));
        assert!(is_offset_checkpoint(&completion_cp));
        assert!(!is_offset_checkpoint(&real));
    }
}
