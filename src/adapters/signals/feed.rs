// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! JSON Feed 1.1 signal source over HTTPS (RFC 0229 §3, A4, A5, A9).
//!
//! # Enforcement points
//!
//! - Target validation: every URL (configured or reached through a redirect) must be `https`
//!   on port 443 without userinfo, and an IP-literal host must pass the shared allow list.
//!   Host names are validated inside the injected resolver, which rejects the whole lookup when
//!   any address is forbidden, so the connection can only use validated addresses.
//! - Redirects are never followed by the client; the adapter follows at most 3 hops by hand and
//!   re-validates every hop. Conditional headers are only sent for the configured feed URL.
//! - One deadline covers the whole chain plus the body; the per-request and connect timeouts
//!   of the production transport are backstops only.
//! - Error reasons name a class, a field or a status code, never a URL or a header value.
//!
//! # Cursor
//!
//! For feed sources `SourceCursor::value` is the lowercase hex SHA-256 of the last `200` body
//! (empty until the first one); a `200` whose body digest equals it is `Unchanged` even when the
//! server sent no validators. Validators are bound to the feed URL by the persisted
//! `feed_url` column: the watcher resets the state when the configured URL changes (A6), so the
//! adapter sends whatever validators the carried cursor holds.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::contracts::signals::{
    ConditionalValidators, ExternalSignal, SignalSourceCounters, SignalSourceError, SignalSourceId,
    SignalSourcePort, SourceCursor, SourcePoll,
};
use crate::kernel::json_digest::canonical_json;
use crate::kernel::signal_headline::sanitise_headline;

use super::address::{ForbiddenAddress, is_allowed_address, literal_address};

/// Default response body cap in bytes (RFC 0229 §3.1).
pub const DEFAULT_MAX_BODY_BYTES: usize = 1_048_576;

/// Deadline for the whole redirect chain plus the body (RFC 0229 A4).
pub const POLL_DEADLINE: Duration = Duration::from_secs(8);

/// Redirect hops the adapter follows by hand (RFC 0229 §3.2).
pub const MAX_REDIRECT_HOPS: usize = 3;

/// The only accepted JSON Feed version.
const JSON_FEED_VERSION: &str = "https://jsonfeed.org/version/1.1";
const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];
const HTTP_OK: u16 = 200;
const HTTP_NOT_MODIFIED: u16 = 304;

/// Configuration of one feed source.
#[derive(Clone)]
pub struct FeedSourceConfig {
    source_id: SignalSourceId,
    feed_url: Url,
    max_body_bytes: usize,
}

impl std::fmt::Debug for FeedSourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL may be sensitive; only the validated identifier is printable.
        f.debug_struct("FeedSourceConfig")
            .field("id", &self.source_id)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish_non_exhaustive()
    }
}

impl FeedSourceConfig {
    /// Validates a feed source configuration.
    ///
    /// `feed_url` must be an absolute `https` URL on port 443 without userinfo or fragment; an
    /// IP-literal host outside the allow list is [`SignalSourceError::ForbiddenTarget`], every
    /// other defect is [`SignalSourceError::InvalidConfig`] naming `feed_url`. Failures name
    /// the field, never the value.
    pub fn new(
        source_id: &str,
        feed_url: &str,
        max_body_bytes: Option<usize>,
    ) -> Result<Self, SignalSourceError> {
        let source_id = SignalSourceId::new(source_id)?;
        let max_body_bytes = max_body_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES);
        if max_body_bytes == 0 {
            return Err(SignalSourceError::InvalidConfig {
                field: "max_body_bytes",
                reason: "must be a positive integer".to_string(),
            });
        }
        let feed_url =
            Url::parse(feed_url).map_err(|_| invalid_url("must be an absolute https URL"))?;
        match check_target(&feed_url) {
            Ok(()) => {}
            Err(TargetDefect::ForbiddenLiteral) => {
                return Err(SignalSourceError::ForbiddenTarget {
                    reason: "feed_url host is a forbidden IP literal".to_string(),
                });
            }
            Err(TargetDefect::Defect(reason)) => return Err(invalid_url(reason)),
        }
        if feed_url.fragment().is_some() {
            return Err(invalid_url("fragment is not allowed"));
        }
        Ok(Self {
            source_id,
            feed_url,
            max_body_bytes,
        })
    }

    /// The validated source identifier.
    pub fn source_id(&self) -> &SignalSourceId {
        &self.source_id
    }

    /// The normalised feed URL; it is persisted as `feed_url` and compared on restart (A6).
    pub fn feed_url(&self) -> &str {
        self.feed_url.as_str()
    }

    /// The response body cap in bytes.
    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }
}

fn invalid_url(reason: &str) -> SignalSourceError {
    SignalSourceError::InvalidConfig {
        field: "feed_url",
        reason: reason.to_string(),
    }
}

enum TargetDefect {
    Defect(&'static str),
    ForbiddenLiteral,
}

/// Shared target decision for the configured URL and every redirect hop.
fn check_target(url: &Url) -> Result<(), TargetDefect> {
    if url.scheme() != "https" {
        return Err(TargetDefect::Defect("scheme must be https"));
    }
    let host = url
        .host_str()
        .ok_or(TargetDefect::Defect("host is required"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TargetDefect::Defect("userinfo is not allowed"));
    }
    // `Url` drops an explicit default port, so any remaining port is a non-default one.
    if url.port().is_some() {
        return Err(TargetDefect::Defect("only port 443 is allowed"));
    }
    // An IP literal never reaches the resolver (RFC 0229 §3.2).
    match literal_address(host) {
        Some(address) if !is_allowed_address(address) => Err(TargetDefect::ForbiddenLiteral),
        _ => Ok(()),
    }
}

/// One HTTPS request the adapter hands to the transport.
#[derive(Clone)]
pub struct FeedRequest {
    /// Absolute, already validated URL.
    pub url: Url,
    /// `ETag` to send as `If-None-Match`; part of a conditional request.
    pub etag: Option<String>,
    /// `Last-Modified` to send as `If-Modified-Since`.
    pub last_modified: Option<String>,
}

impl std::fmt::Debug for FeedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL and the validators may be sensitive; only their presence is printable.
        f.debug_struct("FeedRequest")
            .field("has_etag", &self.etag.is_some())
            .field("has_last_modified", &self.last_modified.is_some())
            .finish_non_exhaustive()
    }
}

/// Body chunks of a response; dropping the stream aborts the read.
pub type FeedBody = Pin<Box<dyn Stream<Item = Result<Vec<u8>, SignalSourceError>> + Send>>;

/// One HTTP response as seen by the adapter.
pub struct FeedHttpResponse {
    /// Status code; redirects are not followed by the transport.
    pub status: u16,
    /// `Location` of a redirect response.
    pub location: Option<String>,
    /// `ETag` of a `200` or `304` response.
    pub etag: Option<String>,
    /// `Last-Modified` of a `200` or `304` response.
    pub last_modified: Option<String>,
    /// `Content-Type` of a `200` response.
    pub content_type: Option<String>,
    /// `Content-Length` when the server sent one.
    pub content_length: Option<u64>,
    /// Streaming body; a `304` carries an empty stream.
    pub body: FeedBody,
}

impl std::fmt::Debug for FeedHttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Header values and the body never enter debug output.
        f.debug_struct("FeedHttpResponse")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .finish_non_exhaustive()
    }
}

/// Performs one request; production uses [`ReqwestTransport`], tests inject a scripted one.
#[async_trait]
pub trait FeedTransport: Send + Sync {
    /// Sends the request and returns the response with a streaming body.
    async fn send(&self, request: FeedRequest) -> Result<FeedHttpResponse, SignalSourceError>;
}

/// Production transport (RFC 0229 §3.2).
///
/// The client never follows redirects, ignores proxy settings, accepts `https` only and
/// resolves through the injected validating resolver. Each request and the connect phase are
/// bounded by [`POLL_DEADLINE`] as backstops for the adapter-level deadline.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl std::fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl ReqwestTransport {
    /// Builds the transport around a validating resolver.
    pub fn new<R: reqwest::dns::Resolve + 'static>(
        resolver: Arc<R>,
    ) -> Result<Self, SignalSourceError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .https_only(true)
            .connect_timeout(POLL_DEADLINE)
            .dns_resolver(resolver)
            .build()
            .map_err(|_| SignalSourceError::Transport {
                reason: "cannot build the HTTPS client".to_string(),
            })?;
        Ok(Self { client })
    }
}

#[async_trait]
impl FeedTransport for ReqwestTransport {
    async fn send(&self, request: FeedRequest) -> Result<FeedHttpResponse, SignalSourceError> {
        let mut builder = self.client.get(request.url).timeout(POLL_DEADLINE);
        if let Some(etag) = request.etag.as_deref() {
            builder = builder.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = request.last_modified.as_deref() {
            builder = builder.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
        }
        let response = builder.send().await.map_err(map_reqwest_error)?;
        let status = response.status().as_u16();
        let location = header_text(&response, reqwest::header::LOCATION);
        let etag = header_text(&response, reqwest::header::ETAG);
        let last_modified = header_text(&response, reqwest::header::LAST_MODIFIED);
        let content_type = header_text(&response, reqwest::header::CONTENT_TYPE);
        let content_length = response.content_length();
        let body = Box::pin(
            response
                .bytes_stream()
                .map(|chunk| chunk.map(|chunk| chunk.to_vec()).map_err(map_reqwest_error)),
        );
        Ok(FeedHttpResponse {
            status,
            location,
            etag,
            last_modified,
            content_type,
            content_length,
            body,
        })
    }
}

fn header_text(response: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn map_reqwest_error(error: reqwest::Error) -> SignalSourceError {
    // The reqwest message quotes the URL; only a class is carried.
    if has_forbidden_cause(&error) {
        // A hop the resolver rejected is a forbidden target, not a transport failure.
        return SignalSourceError::ForbiddenTarget {
            reason: "host resolved to a forbidden address".to_string(),
        };
    }
    if error.is_timeout() {
        return SignalSourceError::Timeout {
            reason: "request exceeded its deadline".to_string(),
        };
    }
    let class = if error.is_connect() {
        "connect"
    } else if error.is_request() {
        "request"
    } else if error.is_body() {
        "body"
    } else if error.is_decode() {
        "decode"
    } else {
        "transport"
    };
    SignalSourceError::Transport {
        reason: format!("https {class} failure"),
    }
}

/// Walks the error chain for the typed resolver rejection; never matches message text.
fn has_forbidden_cause(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(current) = cause {
        if current.downcast_ref::<ForbiddenAddress>().is_some() {
            return true;
        }
        cause = current.source();
    }
    false
}

/// JSON Feed signal source.
pub struct FeedSource {
    config: FeedSourceConfig,
    transport: Arc<dyn FeedTransport>,
    deadline: Duration,
    skipped_no_identity: AtomicU64,
}

impl std::fmt::Debug for FeedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedSource")
            .field("id", self.config.source_id())
            .finish_non_exhaustive()
    }
}

impl FeedSource {
    /// Builds a source with the production deadline.
    pub fn new(config: FeedSourceConfig, transport: Arc<dyn FeedTransport>) -> Self {
        Self::with_deadline(config, transport, POLL_DEADLINE)
    }

    /// Builds a source with an explicit deadline; used by the timing tests only.
    pub fn with_deadline(
        config: FeedSourceConfig,
        transport: Arc<dyn FeedTransport>,
        deadline: Duration,
    ) -> Self {
        Self {
            config,
            transport,
            deadline,
            skipped_no_identity: AtomicU64::new(0),
        }
    }

    /// The configuration this source was built with.
    pub fn config(&self) -> &FeedSourceConfig {
        &self.config
    }

    /// Entries the most recent poll skipped because they had no `id`, `url` or content.
    pub fn skipped_no_identity(&self) -> u64 {
        self.skipped_no_identity.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl SignalSourcePort for FeedSource {
    /// Polls the feed once; see the module documentation for the cursor and deadline rules.
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        self.skipped_no_identity.store(0, Ordering::Relaxed);
        // Dropping the inner future on expiry drops the in-flight request with it.
        tokio::time::timeout(self.deadline, poll_once(self, cursor))
            .await
            .unwrap_or(Err(SignalSourceError::Timeout {
                reason: "the whole redirect chain and body exceeded the deadline".to_string(),
            }))
    }

    fn counters(&self) -> SignalSourceCounters {
        SignalSourceCounters {
            skipped_no_identity: self.skipped_no_identity(),
            ..SignalSourceCounters::default()
        }
    }
}

async fn poll_once(
    source: &FeedSource,
    cursor: Option<&SourceCursor>,
) -> Result<SourcePoll, SignalSourceError> {
    let saved = cursor.cloned().unwrap_or_default();
    let mut url = source.config.feed_url.clone();
    let mut conditional = saved.validators.clone();
    let mut conditional_sent;
    let mut hops = 0usize;

    let response = loop {
        conditional_sent = !conditional.is_empty();
        let request = FeedRequest {
            url: url.clone(),
            etag: conditional.etag.clone(),
            last_modified: conditional.last_modified.clone(),
        };
        let response = source.transport.send(request).await?;
        if !REDIRECT_STATUSES.contains(&response.status) {
            break response;
        }
        if hops == MAX_REDIRECT_HOPS {
            return Err(SignalSourceError::Malformed {
                reason: format!("more than {MAX_REDIRECT_HOPS} redirect hops"),
            });
        }
        hops += 1;
        let location = response.location.ok_or(SignalSourceError::Malformed {
            reason: "redirect without a Location header".to_string(),
        })?;
        let next = url
            .join(&location)
            .map_err(|_| SignalSourceError::Malformed {
                reason: "redirect Location is not a valid URL".to_string(),
            })?;
        check_target(&next).map_err(|defect| forbidden(defect, "redirect target"))?;
        // Validators belong to the configured URL and are never sent to another one.
        conditional = ConditionalValidators::default();
        url = next;
    };

    // Validators are bound to the configured URL (RFC 0229 §3.3): those of a redirect target
    // are never persisted, so they can never be sent to the configured URL on the next poll.
    let validators = if url == source.config.feed_url {
        ConditionalValidators {
            etag: response.etag.clone(),
            last_modified: response.last_modified.clone(),
        }
    } else {
        ConditionalValidators::default()
    };
    match response.status {
        HTTP_NOT_MODIFIED => {
            if !conditional_sent {
                return Err(SignalSourceError::Malformed {
                    reason: "304 for a request without conditional headers".to_string(),
                });
            }
            // A `304` updates the header fields it carries (RFC 9110 §15.4.5): merge per
            // field so a validator the response omitted is not dropped.
            let validators = ConditionalValidators {
                etag: validators.etag.or_else(|| saved.validators.etag.clone()),
                last_modified: validators
                    .last_modified
                    .or_else(|| saved.validators.last_modified.clone()),
            };
            Ok(SourcePoll::Unchanged {
                cursor: SourceCursor {
                    value: saved.value,
                    resume_after: None,
                    validators,
                },
                files: Vec::new(),
            })
        }
        HTTP_OK => {
            let body = read_body(source, response).await?;
            let body_digest = hex_digest(&body);
            let cursor = SourceCursor {
                value: body_digest.clone(),
                resume_after: None,
                validators,
            };
            if !saved.value.is_empty() && saved.value == body_digest {
                return Ok(SourcePoll::Unchanged {
                    cursor,
                    files: Vec::new(),
                });
            }
            let entries = parse_feed(
                source.config.source_id(),
                &body,
                &source.skipped_no_identity,
            )?;
            Ok(SourcePoll::Changed {
                cursor,
                entries,
                budget_exhausted: false,
                files: Vec::new(),
            })
        }
        status => Err(SignalSourceError::Malformed {
            reason: format!("unexpected HTTP status {status}"),
        }),
    }
}

fn forbidden(defect: TargetDefect, subject: &str) -> SignalSourceError {
    let reason = match defect {
        TargetDefect::Defect(reason) => format!("{subject}: {reason}"),
        TargetDefect::ForbiddenLiteral => format!("{subject} host is a forbidden IP literal"),
    };
    SignalSourceError::ForbiddenTarget { reason }
}

/// Checks `Content-Length` up front and aborts the stream at the cap when the length is
/// unknown or lies (RFC 0229 §3.1).
async fn read_body(
    source: &FeedSource,
    response: FeedHttpResponse,
) -> Result<Vec<u8>, SignalSourceError> {
    let cap = source.config.max_body_bytes;
    let too_large = || SignalSourceError::TooLarge {
        reason: "response body exceeds max_body_bytes".to_string(),
    };
    if response
        .content_length
        .is_some_and(|length| length > cap as u64)
    {
        return Err(too_large());
    }
    let content_type = response
        .content_type
        .as_deref()
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .ok_or(SignalSourceError::Malformed {
            reason: "response without Content-Type".to_string(),
        })?;
    if !content_type.eq_ignore_ascii_case("application/feed+json")
        && !content_type.eq_ignore_ascii_case("application/json")
    {
        return Err(SignalSourceError::Malformed {
            reason: "unsupported media type".to_string(),
        });
    }
    let mut stream = response.body;
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > cap {
            // Dropping the stream aborts the read; nothing over the cap is buffered.
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn parse_feed(
    source_id: &SignalSourceId,
    body: &[u8],
    skipped_no_identity: &AtomicU64,
) -> Result<Vec<ExternalSignal>, SignalSourceError> {
    let malformed = |reason: &str| SignalSourceError::Malformed {
        reason: reason.to_string(),
    };
    let document: Value =
        serde_json::from_slice(body).map_err(|_| malformed("body is not JSON"))?;
    let feed = document
        .as_object()
        .ok_or_else(|| malformed("feed document is not a JSON object"))?;
    if feed.get("version").and_then(Value::as_str) != Some(JSON_FEED_VERSION) {
        return Err(malformed("unsupported JSON Feed version"));
    }
    let items = feed
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("items is missing or not an array"))?;
    let observed_at_millis = epoch_millis();
    let mut signals = Vec::with_capacity(items.len());
    for item in items {
        let Some(entry) = item.as_object() else {
            skipped_no_identity.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let text = |field: &str| {
            entry
                .get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let key = text("id")
            .map(str::to_string)
            .or_else(|| text("url").map(str::to_string))
            .or_else(|| {
                text("content_html")
                    .or_else(|| text("content_text"))
                    .map(|content| hex_digest(content.as_bytes()))
            });
        let Some(key) = key else {
            skipped_no_identity.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        signals.push(ExternalSignal {
            source_id: source_id.clone(),
            key,
            content_digest: Sha256::digest(canonical_json(item).as_bytes()).into(),
            headline: sanitise_headline(text("title").unwrap_or_default()),
            observed_at_millis,
        });
    }
    Ok(signals)
}

fn epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::adapters::signals::address::ValidatingResolver;

    const FEED_URL: &str = "https://feeds.example.com/feed.json";

    enum Step {
        Redirect(&'static str),
        /// `200` with a body sent in chunks; `Content-Length` and `ETag` only when `Some`.
        Body(Vec<Vec<u8>>, Option<u64>, Option<&'static str>),
        /// `200` whose body yields nothing for `duration`.
        Stall(Duration),
        Status(u16, Option<&'static str>),
        /// `200` with the given `Content-Type` and an empty body.
        ContentType(&'static str),
        Fail(SignalSourceError),
    }

    /// Scripted transport; it never opens a connection.
    struct Scripted {
        steps: Mutex<VecDeque<Step>>,
        requests: Mutex<Vec<FeedRequest>>,
    }

    impl Scripted {
        fn new(steps: Vec<Step>) -> Arc<Self> {
            Arc::new(Self {
                steps: Mutex::new(steps.into()),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<FeedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl FeedTransport for Scripted {
        async fn send(&self, request: FeedRequest) -> Result<FeedHttpResponse, SignalSourceError> {
            self.requests.lock().unwrap().push(request);
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Step::Status(503, None));
            Ok(match step {
                Step::Redirect(location) => FeedHttpResponse {
                    location: Some(location.to_string()),
                    ..response(302, None)
                },
                Step::Body(chunks, content_length, etag) => FeedHttpResponse {
                    content_length,
                    etag: etag.map(str::to_string),
                    body: Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok))),
                    ..response(200, None)
                },
                Step::Stall(duration) => FeedHttpResponse {
                    body: Box::pin(futures_util::stream::once(async move {
                        tokio::time::sleep(duration).await;
                        Ok(Vec::new())
                    })),
                    ..response(200, None)
                },
                Step::Status(status, etag) => response(status, etag),
                Step::ContentType(content_type) => FeedHttpResponse {
                    content_type: Some(content_type.to_string()),
                    ..response(200, None)
                },
                Step::Fail(error) => return Err(error),
            })
        }
    }

    fn response(status: u16, etag: Option<&str>) -> FeedHttpResponse {
        FeedHttpResponse {
            status,
            location: None,
            etag: etag.map(str::to_string),
            last_modified: None,
            content_type: Some("application/feed+json; charset=utf-8".to_string()),
            content_length: None,
            body: Box::pin(futures_util::stream::empty()),
        }
    }

    fn ok(body: &str, etag: Option<&'static str>) -> Step {
        Step::Body(
            vec![body.as_bytes().to_vec()],
            Some(body.len() as u64),
            etag,
        )
    }

    fn feed_body(items: Vec<Value>) -> String {
        serde_json::to_string(&serde_json::json!({
            "version": JSON_FEED_VERSION,
            "title": "Feed",
            "items": items,
        }))
        .unwrap()
    }

    fn item(id: &str, title: &str, content: &str) -> Value {
        serde_json::json!({"id": id, "title": title, "content_html": content})
    }

    fn config() -> FeedSourceConfig {
        FeedSourceConfig::new("releases", FEED_URL, None).unwrap()
    }

    fn source(transport: Arc<Scripted>) -> FeedSource {
        FeedSource::with_deadline(config(), transport, Duration::from_secs(1))
    }

    fn cursor(value: &str, etag: Option<&str>) -> SourceCursor {
        SourceCursor {
            value: value.to_string(),
            resume_after: None,
            validators: ConditionalValidators {
                etag: etag.map(str::to_string),
                last_modified: None,
            },
        }
    }

    async fn poll_entries(source: &FeedSource) -> Vec<ExternalSignal> {
        match source.poll(None).await.unwrap() {
            SourcePoll::Changed { entries, .. } => entries,
            other => panic!("expected a changed poll, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn changed_response_persists_validators_and_body_digest() {
        let body = feed_body(vec![item("a", "A", "<p>a</p>")]);
        let transport = Scripted::new(vec![ok(&body, Some("\"v1\""))]);
        let outcome = source(transport).poll(None).await.unwrap();
        let SourcePoll::Changed {
            cursor,
            entries,
            budget_exhausted,
            files,
        } = &outcome
        else {
            panic!("first poll must be changed");
        };
        assert_eq!(cursor.validators.etag.as_deref(), Some("\"v1\""));
        assert_eq!(cursor.value, hex_digest(body.as_bytes()));
        assert_eq!(cursor.resume_after, None);
        assert!(!budget_exhausted);
        assert!(files.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source_id, *config().source_id());
        assert_eq!(entries[0].key, "a");
        assert_eq!(entries[0].headline, "A");
        assert!(entries[0].observed_at_millis > 0);
    }

    #[tokio::test]
    async fn not_modified_is_unchanged_with_preserved_validators() {
        let saved = cursor("ab", Some("\"v1\""));
        let transport = Scripted::new(vec![Step::Status(304, None)]);
        let outcome = source(transport.clone()).poll(Some(&saved)).await.unwrap();
        assert_eq!(
            outcome,
            SourcePoll::Unchanged {
                cursor: saved.clone(),
                files: Vec::new(),
            }
        );
        assert_eq!(transport.requests()[0].etag.as_deref(), Some("\"v1\""));

        // A 304 that refreshes the ETag persists the new one and keeps the body digest.
        let transport = Scripted::new(vec![Step::Status(304, Some("\"v2\""))]);
        let outcome = source(transport).poll(Some(&saved)).await.unwrap();
        assert_eq!(outcome.cursor().validators.etag.as_deref(), Some("\"v2\""));
        assert_eq!(outcome.cursor().value, "ab");

        // A validator the 304 omits stays in the cursor.
        let mut saved = saved;
        saved.validators.last_modified = Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string());
        let transport = Scripted::new(vec![Step::Status(304, Some("\"v3\""))]);
        let outcome = source(transport).poll(Some(&saved)).await.unwrap();
        assert_eq!(outcome.cursor().validators.etag.as_deref(), Some("\"v3\""));
        assert_eq!(
            outcome.cursor().validators.last_modified,
            saved.validators.last_modified
        );
    }

    #[tokio::test]
    async fn unconditional_304_is_malformed() {
        let transport = Scripted::new(vec![Step::Status(304, Some("\"v1\""))]);
        let error = source(transport).poll(None).await.unwrap_err();
        assert_eq!(
            error,
            SignalSourceError::Malformed {
                reason: "304 for a request without conditional headers".to_string()
            }
        );
    }

    #[tokio::test]
    async fn same_body_without_validators_is_unchanged() {
        let body = feed_body(vec![item("a", "A", "x")]);
        let transport = Scripted::new(vec![ok(&body, None)]);
        let saved = SourceCursor {
            value: hex_digest(body.as_bytes()),
            ..Default::default()
        };
        let outcome = source(transport.clone()).poll(Some(&saved)).await.unwrap();
        assert!(matches!(outcome, SourcePoll::Unchanged { .. }));
        assert!(transport.requests()[0].etag.is_none());
    }

    #[tokio::test]
    async fn changed_etag_yields_entries() {
        let body = feed_body(vec![item("b", "B", "y")]);
        let transport = Scripted::new(vec![ok(&body, Some("\"v2\""))]);
        let saved = cursor(&hex_digest(b"old"), Some("\"v1\""));
        let outcome = source(transport.clone()).poll(Some(&saved)).await.unwrap();
        assert_eq!(outcome.cursor().validators.etag.as_deref(), Some("\"v2\""));
        assert!(matches!(outcome, SourcePoll::Changed { .. }));
        assert_eq!(transport.requests()[0].etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn invalid_targets_are_rejected_at_configuration_without_a_request() {
        for bad in ["http://feeds.example.com/feed.json", "file:///etc/passwd"] {
            assert_eq!(
                FeedSourceConfig::new("releases", bad, None).unwrap_err(),
                invalid_url("scheme must be https"),
                "{bad}"
            );
        }
        for literal in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.2.1",
            "[64:ff9b::a9fe:a9fe]",
            "[::ffff:169.254.169.254]",
            "[2002:a9fe:a9fe::1]",
            "[2001:0::1]",
            "[2001:db8::1]",
            "[fd00::1]",
            "[fe80::1]",
        ] {
            let error =
                FeedSourceConfig::new("releases", &format!("https://{literal}/f.json"), None)
                    .unwrap_err();
            assert_eq!(
                error,
                SignalSourceError::ForbiddenTarget {
                    reason: "feed_url host is a forbidden IP literal".to_string()
                },
                "{literal}"
            );
            assert_eq!(
                FeedSourceConfig::new("releases", &format!("https://{literal}:443/f.json"), None)
                    .unwrap_err(),
                error,
                "{literal}"
            );
        }
        assert!(FeedSourceConfig::new("releases", "https://93.184.216.34/feed.json", None).is_ok());
        // `Url` drops an empty userinfo at parse time, so nothing is ever sent for it.
        let empty_userinfo =
            FeedSourceConfig::new("releases", "https://@feeds.example.com/feed.json", None)
                .unwrap();
        assert_eq!(empty_userinfo.feed_url(), FEED_URL);
        for (bad, reason) in [
            (
                "https://user:pw@feeds.example.com/feed.json",
                "userinfo is not allowed",
            ),
            (
                "https://feeds.example.com:8443/feed.json",
                "only port 443 is allowed",
            ),
            (
                "https://feeds.example.com/feed.json#top",
                "fragment is not allowed",
            ),
            ("feed.json", "must be an absolute https URL"),
            ("mailto:feeds@example.com", "scheme must be https"),
        ] {
            assert_eq!(
                FeedSourceConfig::new("releases", bad, None).unwrap_err(),
                invalid_url(reason),
                "{bad}"
            );
        }
        assert_eq!(
            FeedSourceConfig::new("releases", FEED_URL, Some(0)).unwrap_err(),
            SignalSourceError::InvalidConfig {
                field: "max_body_bytes",
                reason: "must be a positive integer".to_string()
            }
        );
        assert!(FeedSourceConfig::new("BAD", FEED_URL, None).is_err());

        let config = FeedSourceConfig::new(
            "releases",
            "https://feeds.example.com:443/feed.json",
            Some(2),
        )
        .unwrap();
        assert_eq!(
            config.feed_url(),
            FEED_URL,
            "the default port is normalised away"
        );
        assert_eq!(config.max_body_bytes(), 2);
        let debug = format!("{config:?}");
        assert!(debug.contains("releases") && !debug.contains("feeds.example.com"));
        let request = FeedRequest {
            url: config.feed_url.clone(),
            etag: Some("\"secret-etag\"".to_string()),
            last_modified: None,
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("has_etag: true") && !debug.contains("secret"));
        assert!(!debug.contains("feeds.example.com"));
    }

    #[tokio::test]
    async fn redirect_is_revalidated_per_hop() {
        let body = feed_body(vec![item("a", "A", "x")]);
        let transport = Scripted::new(vec![
            Step::Redirect("/moved/feed.json"),
            ok(&body, Some("\"m\"")),
        ]);
        let saved = cursor(&hex_digest(b"old"), Some("\"v1\""));
        let outcome = source(transport.clone()).poll(Some(&saved)).await.unwrap();
        assert!(matches!(outcome, SourcePoll::Changed { .. }));
        assert_eq!(
            outcome.cursor().validators,
            ConditionalValidators::default(),
            "validators of the redirect target are not persisted"
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            requests[1].url.as_str(),
            "https://feeds.example.com/moved/feed.json"
        );
        assert!(requests[1].etag.is_none(), "validators never cross URLs");
    }

    #[tokio::test]
    async fn redirect_to_forbidden_target_is_rejected_before_the_hop() {
        for target in [
            "https://127.0.0.1/feed.json",
            "https://169.254.169.254/latest/meta-data",
            "https://[64:ff9b::a9fe:a9fe]/feed.json",
            "http://feeds.example.com/feed.json",
            "https://user@feeds.example.com/feed.json",
            "https://feeds.example.com:8443/feed.json",
        ] {
            let transport = Scripted::new(vec![Step::Redirect(target)]);
            let error = source(transport.clone()).poll(None).await.unwrap_err();
            assert!(
                matches!(error, SignalSourceError::ForbiddenTarget { .. }),
                "{target}: {error:?}"
            );
            assert_eq!(transport.requests().len(), 1, "{target}");
        }
    }

    #[tokio::test]
    async fn too_many_redirect_hops_and_missing_location_are_malformed() {
        let transport = Scripted::new(vec![
            Step::Redirect("/1"),
            Step::Redirect("/2"),
            Step::Redirect("/3"),
            Step::Redirect("/4"),
            Step::Redirect("/5"),
        ]);
        let error = source(transport.clone()).poll(None).await.unwrap_err();
        assert_eq!(
            error,
            SignalSourceError::Malformed {
                reason: "more than 3 redirect hops".to_string()
            }
        );
        assert_eq!(transport.requests().len(), 4);

        let transport = Scripted::new(vec![Step::Status(302, None)]);
        assert_eq!(
            source(transport).poll(None).await.unwrap_err(),
            SignalSourceError::Malformed {
                reason: "redirect without a Location header".to_string()
            }
        );
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_with_and_without_content_length() {
        let chunks = || vec![vec![b'x'; 40], vec![b'x'; 40]];
        let config = FeedSourceConfig::new("releases", FEED_URL, Some(64)).unwrap();
        let too_large = SignalSourceError::TooLarge {
            reason: "response body exceeds max_body_bytes".to_string(),
        };

        let transport = Scripted::new(vec![Step::Body(chunks(), Some(80), None)]);
        let source = FeedSource::with_deadline(config.clone(), transport, Duration::from_secs(1));
        assert_eq!(source.poll(None).await.unwrap_err(), too_large);

        let transport = Scripted::new(vec![Step::Body(chunks(), None, None)]);
        let source = FeedSource::with_deadline(config, transport, Duration::from_secs(1));
        assert_eq!(source.poll(None).await.unwrap_err(), too_large);

        // A body exactly at the cap is read in full (and then fails as non-JSON).
        let config = FeedSourceConfig::new("releases", FEED_URL, Some(80)).unwrap();
        let transport = Scripted::new(vec![Step::Body(chunks(), Some(80), None)]);
        let source = FeedSource::with_deadline(config, transport, Duration::from_secs(1));
        assert_eq!(
            source.poll(None).await.unwrap_err(),
            SignalSourceError::Malformed {
                reason: "body is not JSON".to_string()
            }
        );
    }

    #[tokio::test]
    async fn whole_redirect_chain_exceeds_deadline_is_timeout() {
        let transport = Scripted::new(vec![
            Step::Redirect("/1"),
            Step::Stall(Duration::from_millis(120)),
        ]);
        let source =
            FeedSource::with_deadline(config(), transport.clone(), Duration::from_millis(100));
        assert_eq!(
            source.poll(None).await.unwrap_err(),
            SignalSourceError::Timeout {
                reason: "the whole redirect chain and body exceeded the deadline".to_string()
            }
        );
        assert_eq!(
            transport.requests().len(),
            2,
            "the chain is abandoned, not retried"
        );
    }

    #[tokio::test]
    async fn transport_timeouts_are_not_retried() {
        let transport = Scripted::new(vec![Step::Fail(SignalSourceError::Timeout {
            reason: "request exceeded its deadline".to_string(),
        })]);
        let error = source(transport.clone()).poll(None).await.unwrap_err();
        assert!(matches!(error, SignalSourceError::Timeout { .. }));
        assert_eq!(transport.requests().len(), 1);
    }

    #[tokio::test]
    async fn entries_without_identity_are_skipped_and_counted() {
        let body = feed_body(vec![
            item("a", "A", "x"),
            serde_json::json!({"url": "https://example.com/1", "title": "U"}),
            serde_json::json!({"content_text": "only content"}),
            serde_json::json!({"title": "nothing else"}),
            Value::String("not an object".to_string()),
        ]);
        let source = source(Scripted::new(vec![ok(&body, None)]));
        let entries = poll_entries(&source).await;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].key, "https://example.com/1");
        assert_eq!(entries[2].key, hex_digest(b"only content"));
        assert_eq!(source.skipped_no_identity(), 2);
    }

    #[tokio::test]
    async fn headline_is_sanitised_and_truncated_on_a_utf8_boundary() {
        let long = "é😀".repeat(200);
        let body = feed_body(vec![item(
            "a",
            &format!("\x1b[31mred\x1b[0m{long}\x07"),
            "x",
        )]);
        let source = source(Scripted::new(vec![ok(&body, None)]));
        let headline = poll_entries(&source).await.remove(0).headline;
        assert!(headline.starts_with("red"));
        assert!(headline.len() <= 512);
        assert!(headline.chars().all(|character| !character.is_control()));
    }

    #[tokio::test]
    async fn digest_uses_canonical_json_and_tracks_content_changes() {
        // Raw documents, so the key order differs between the first two on the wire.
        let raw_feed =
            |entry: &str| format!(r#"{{"version":"{JSON_FEED_VERSION}","items":[{entry}]}}"#);
        let mut digests: Vec<[u8; 32]> = Vec::new();
        for body in [
            raw_feed(r#"{"content_html":"<p>1</p>","id":"a","url":"https://e.com/1"}"#),
            raw_feed(r#"{"url":"https://e.com/1","id":"a","content_html":"<p>1</p>"}"#),
            raw_feed(r#"{"content_html":"<p>2</p>","id":"a","url":"https://e.com/1"}"#),
        ] {
            let transport = Scripted::new(vec![ok(&body, None)]);
            digests.push(
                poll_entries(&source(transport))
                    .await
                    .remove(0)
                    .content_digest,
            );
        }
        assert_eq!(digests[0], digests[1], "key order must not matter");
        assert_ne!(digests[0], digests[2], "edited content is a new signal");
    }

    #[tokio::test]
    async fn malformed_documents_are_rejected() {
        let cases: [(&str, &str); 4] = [
            ("not json", "body is not JSON"),
            ("[1,2]", "feed document is not a JSON object"),
            (
                r#"{"version":"https://jsonfeed.org/version/1.1"}"#,
                "items is missing or not an array",
            ),
            (
                r#"{"version":"https://jsonfeed.org/version/1","items":[]}"#,
                "unsupported JSON Feed version",
            ),
        ];
        for (body, reason) in cases {
            let transport = Scripted::new(vec![ok(body, None)]);
            assert_eq!(
                source(transport).poll(None).await.unwrap_err(),
                SignalSourceError::Malformed {
                    reason: reason.to_string()
                },
                "{body}"
            );
        }
        let transport = Scripted::new(vec![Step::Status(503, None)]);
        assert_eq!(
            source(transport).poll(None).await.unwrap_err(),
            SignalSourceError::Malformed {
                reason: "unexpected HTTP status 503".to_string()
            }
        );
    }

    #[tokio::test]
    async fn unsupported_media_type_is_malformed() {
        for content_type in ["text/html", "application/atom+xml"] {
            let transport = Scripted::new(vec![Step::ContentType(content_type)]);
            assert_eq!(
                source(transport).poll(None).await.unwrap_err(),
                SignalSourceError::Malformed {
                    reason: "unsupported media type".to_string()
                }
            );
        }
        let transport = Scripted::new(vec![Step::ContentType("application/json")]);
        assert_eq!(
            source(transport).poll(None).await.unwrap_err(),
            SignalSourceError::Malformed {
                reason: "body is not JSON".to_string()
            }
        );
    }

    #[test]
    fn production_transport_is_built_with_the_ssrf_client_settings() {
        assert!(ReqwestTransport::new(Arc::new(ValidatingResolver::new())).is_ok());
    }

    #[test]
    fn resolver_rejection_is_classified_as_forbidden_target() {
        // The transport wraps the resolver error in layers that expose `source()`, as
        // reqwest and hyper-util do; `std::io::Error` does not expose it.
        #[derive(Debug)]
        struct Wrapped(Box<dyn std::error::Error + Send + Sync>);
        impl std::fmt::Display for Wrapped {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("wrapped")
            }
        }
        impl std::error::Error for Wrapped {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&*self.0)
            }
        }
        let nested = Wrapped(Box::new(Wrapped(Box::new(ForbiddenAddress))));
        assert!(has_forbidden_cause(&nested));
        let unrelated = Wrapped(Box::new(std::io::Error::other("lookup failed")));
        assert!(!has_forbidden_cause(&unrelated));
        let direct = ForbiddenAddress;
        assert!(has_forbidden_cause(&direct));
    }
}
