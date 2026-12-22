// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 19 Zero-Cost signal ingestion contracts (RFC 0229, spec section 16 Phase 19).
//!
//! A signal source is polled on a fixed interval and yields strongly typed [`ExternalSignal`]
//! values. Signals are persisted and deduplicated; Phase 19 never creates a Task, sends a
//! notice, calls a model or runs a tool, so this module has no dependency on engines or tools.
//!
//! Enforcement points and failure semantics:
//!
//! - Every error reason is a **class or field name**, never a configured value: paths and URLs
//!   may be sensitive and reasons end up in logs (RFC 0229 A7).
//! - [`SignalRepository::commit_poll`] is one `BEGIN IMMEDIATE` transaction; signals and cursor
//!   either both land or neither does, so a restart never re-emits an acknowledged signal.

use async_trait::async_trait;

use super::errors::StorageError;

/// Kind of an external signal source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalSourceKind {
    /// A bounded directory tree that is scanned for regular files.
    Directory,
    /// A JSON Feed 1.1 document fetched over HTTPS.
    Feed,
}

impl SignalSourceKind {
    /// Stable wire name used in the configuration file and the persistence layer.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Feed => "feed",
        }
    }

    /// Parses the wire name; any other spelling is `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "directory" => Some(Self::Directory),
            "feed" => Some(Self::Feed),
            _ => None,
        }
    }
}

/// Stable identifier of a configured source, matching `[a-z0-9_-]{1,64}`.
///
/// The identifier is the only part of a source configuration that may appear in logs, so it is
/// validated once at construction and never contains a path or a URL.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SignalSourceId(String);

impl SignalSourceId {
    /// Maximum identifier length in bytes.
    pub const MAX_LEN: usize = 64;

    /// Validates and builds an identifier.
    ///
    /// Returns [`SignalSourceError::InvalidConfig`] naming the `id` field, never the value.
    pub fn new(value: &str) -> Result<Self, SignalSourceError> {
        if value.is_empty()
            || value.len() > Self::MAX_LEN
            || !value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            })
        {
            return Err(SignalSourceError::InvalidConfig {
                field: "id",
                reason: "must match [a-z0-9_-]{1,64}".to_string(),
            });
        }
        Ok(Self(value.to_string()))
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SignalSourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One observed change; the body itself is never part of the signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSignal {
    /// Source the signal belongs to.
    pub source_id: SignalSourceId,
    /// Stable entry key inside the source (relative path or feed entry identity).
    pub key: String,
    /// SHA-256 of the content bytes; part of the deduplication primary key.
    pub content_digest: [u8; 32],
    /// Human readable summary of at most 512 bytes, sanitised per RFC 0229 A8.
    pub headline: String,
    /// Epoch milliseconds of the first observation.
    pub observed_at_millis: i64,
}

/// Feed conditional request validators; empty for directory sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConditionalValidators {
    /// `ETag` response header value.
    pub etag: Option<String>,
    /// `Last-Modified` response header value.
    pub last_modified: Option<String>,
}

impl ConditionalValidators {
    /// `true` when neither validator is present.
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

/// Opaque per-source cursor persisted between polls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceCursor {
    /// Source-defined cursor value.
    pub value: String,
    /// Directory sources: resume position after an exhausted budget.
    pub resume_after: Option<String>,
    /// Feed sources: validators to send with the next conditional request.
    pub validators: ConditionalValidators,
}

/// Outcome of one poll of a signal source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourcePoll {
    /// Nothing changed; the cursor (and possibly new validators) must still be persisted.
    Unchanged {
        /// Cursor to persist.
        cursor: SourceCursor,
        /// File rows observed by this poll (RFC 0229 section 2); empty for feed sources.
        files: Vec<SignalFileState>,
    },
    /// One or more entries changed, or the scan budget was exhausted.
    Changed {
        /// Cursor to persist.
        cursor: SourceCursor,
        /// Signals to deduplicate and persist.
        entries: Vec<ExternalSignal>,
        /// `true` when the budget ran out; `cursor.resume_after` says where to continue.
        budget_exhausted: bool,
        /// File rows observed by this poll (RFC 0229 section 2); empty for feed sources.
        files: Vec<SignalFileState>,
    },
}

impl SourcePoll {
    /// Cursor to persist for this outcome.
    pub fn cursor(&self) -> &SourceCursor {
        match self {
            Self::Unchanged { cursor, .. } | Self::Changed { cursor, .. } => cursor,
        }
    }

    /// File rows observed by this poll; the caller persists exactly these with the cursor.
    ///
    /// They travel with the poll result because the poll is the only observation of the files:
    /// a second read could see a different state than the one the cursor was computed from.
    pub fn files(&self) -> &[SignalFileState] {
        match self {
            Self::Unchanged { files, .. } | Self::Changed { files, .. } => files,
        }
    }
}

/// Per-file state a directory source persists for cleanup (RFC 0229 section 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalFileState {
    /// Relative path with `/` separators.
    pub rel_path: String,
    /// Modification time in epoch milliseconds.
    pub mtime_millis: i64,
    /// File length in bytes.
    pub len: i64,
    /// SHA-256 of the file content at the time of the scan.
    pub digest: [u8; 32],
}

/// Sanitized counters of the most recent source poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignalSourceCounters {
    /// Regular files read and hashed by a directory source.
    pub files_read: u64,
    /// Directory entries skipped because their names are not UTF-8.
    pub skipped_non_utf8_name: u64,
    /// Directory entries skipped because they are not stable regular files.
    pub skipped_special: u64,
    /// Directory files above the per-file size cap.
    pub skipped_too_large: u64,
    /// Feed entries without a stable identity.
    pub skipped_no_identity: u64,
}

/// Everything one poll writes to `signal_source_state` and `signal_source_files`.
///
/// For a directory source the file table is replaced only after a scan that started from the
/// beginning ([`Self::full_scan`]); a continuation scan upserts the files it processed and leaves
/// the rest, even when it finishes and clears `resume_after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalCommit {
    /// Configured source kind. A mismatch with the stored kind means the source was
    /// reconfigured: the caller must run [`SignalRepository::reset_state`] before polling the
    /// new configuration (RFC 0229 A6); `commit_poll` never resets anything by itself.
    pub kind: SignalSourceKind,
    /// Canonical root of a directory source; `None` for feed sources.
    pub root: Option<String>,
    /// Cursor to persist.
    pub cursor: SourceCursor,
    /// Normalised feed URL; `None` for directory sources.
    pub feed_url: Option<String>,
    /// Digest of the last feed body; `None` for directory sources.
    pub body_digest: Option<[u8; 32]>,
    /// Epoch milliseconds of this poll.
    pub last_polled_at_millis: i64,
    /// File rows the poll observed in the leg it processed (RFC 0229 section 2); rows outside
    /// the leg `(previous resume point, new resume point]` are rejected. Empty for feed sources.
    pub files: Vec<SignalFileState>,
    /// Directory sources: `true` only when this scan started from the root (a full scan).
    /// Feed sources: always `true` (every poll is complete).
    pub full_scan: bool,
}

impl SignalCommit {
    /// Rejects a commit whose kind-specific fields contradict its kind (RFC 0229 A6).
    ///
    /// Returns the offending field name only.
    pub fn validate(&self) -> Result<(), SignalSourceError> {
        let (root_expected, feed_expected) = match self.kind {
            SignalSourceKind::Directory => (true, false),
            SignalSourceKind::Feed => (false, true),
        };
        if self.root.is_some() != root_expected {
            return Err(invalid("root"));
        }
        if self.feed_url.is_some() != feed_expected {
            return Err(invalid("feed_url"));
        }
        if self.body_digest.is_some() != feed_expected {
            return Err(invalid("body_digest"));
        }
        if self.cursor.resume_after.is_some() && !root_expected {
            return Err(invalid("resume_after"));
        }
        if !self.full_scan && !root_expected {
            return Err(invalid("full_scan"));
        }
        if !self.cursor.validators.is_empty() && !feed_expected {
            return Err(invalid("validators"));
        }
        if !self.files.is_empty() && !root_expected {
            return Err(invalid("files"));
        }
        Ok(())
    }
}

/// Persisted state of one source as loaded at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSourceState {
    /// Kind recorded by the last commit.
    pub kind: SignalSourceKind,
    /// Canonical root recorded by the last commit.
    pub root: Option<String>,
    /// Cursor recorded by the last commit.
    pub cursor: SourceCursor,
    /// Normalised feed URL recorded by the last commit.
    pub feed_url: Option<String>,
    /// Digest of the last feed body recorded by the last commit.
    pub body_digest: Option<[u8; 32]>,
    /// Epoch milliseconds of the last committed poll.
    pub last_polled_at_millis: i64,
}

/// Classifies every way a poll can fail; control flow never matches on message text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalSourceError {
    /// The configuration is invalid or unsupported on this platform.
    #[error("invalid signal source configuration: {field}: {reason}")]
    InvalidConfig {
        /// Offending field name, never its value.
        field: &'static str,
        /// Why the field was rejected.
        reason: String,
    },
    /// The target escapes the root or points at a forbidden address.
    #[error("forbidden signal source target: {reason}")]
    ForbiddenTarget {
        /// Why the target was rejected.
        reason: String,
    },
    /// A file, response or enumeration exceeded a configured limit.
    #[error("signal source exceeded a limit: {reason}")]
    TooLarge {
        /// Which limit was exceeded.
        reason: String,
    },
    /// The whole request exceeded its deadline.
    #[error("signal source timed out: {reason}")]
    Timeout {
        /// Which deadline expired.
        reason: String,
    },
    /// A transport-level failure.
    #[error("signal source transport failure: {reason}")]
    Transport {
        /// Error class reported by the transport.
        reason: String,
    },
    /// The response or directory listing violated the contract.
    #[error("malformed signal source response: {reason}")]
    Malformed {
        /// What was malformed.
        reason: String,
    },
    /// The poll was cancelled before it could commit.
    #[error("signal source poll cancelled")]
    Cancelled,
}

fn invalid(field: &'static str) -> SignalSourceError {
    SignalSourceError::InvalidConfig {
        field,
        reason: "inconsistent with the configured source kind".to_string(),
    }
}

/// A pollable signal source (RFC 0229 section 1).
#[async_trait]
pub trait SignalSourcePort: Send + Sync {
    /// Polls the source once, continuing from `cursor` when given.
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError>;

    /// Sanitized counters of the most recent poll; no names, paths, URLs or content.
    fn counters(&self) -> SignalSourceCounters {
        SignalSourceCounters::default()
    }
}

/// Synchronous source whose blocking work must be owned by the watcher's blocking task.
pub trait BlockingSignalSourcePort: Send + Sync + 'static {
    /// Polls with blocking file IO; the caller owns and awaits the blocking `JoinHandle`.
    /// The callback is checked between directory entries and files so cancellation stops new IO.
    fn poll_blocking(
        &self,
        cursor: Option<&SourceCursor>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SourcePoll, SignalSourceError>;

    /// Sanitized counters of the most recent poll.
    fn counters(&self) -> SignalSourceCounters {
        SignalSourceCounters::default()
    }
}

/// Persists signals and source state atomically (RFC 0229 section 5).
///
/// Enforcement point: `commit_poll` inserts every signal with `ON CONFLICT DO NOTHING`, replaces
/// the source state row and rewrites the file rows of the leg this poll processed (from the
/// previous resume point, or from the start of a full scan, up to the new resume point) in one
/// `BEGIN IMMEDIATE` transaction, and returns the number of newly inserted signals. A scan that
/// spans several polls therefore converges to the exact file table when it finishes. A failure
/// anywhere leaves the previous state.
///
/// Reconfiguration (RFC 0229 A6) is a separate, explicit step: when the configured `kind`, root
/// or feed URL differs from [`Self::load_state`], the caller runs [`Self::reset_state`] **before**
/// polling the new configuration, so the first poll is unconditional and its own cursor,
/// validators, body digest and continuation point are persisted unchanged.
#[async_trait]
pub trait SignalRepository: Send + Sync {
    /// Loads the committed state of a source, or `None` when it has never committed.
    async fn load_state(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Option<StoredSourceState>, StorageError>;

    /// Commits one poll outcome.
    async fn commit_poll(
        &self,
        source_id: &SignalSourceId,
        signals: &[ExternalSignal],
        commit: &SignalCommit,
    ) -> Result<u64, StorageError>;

    /// Clears the polling state and file rows of a reconfigured source (RFC 0229 A6).
    ///
    /// Existing signals are kept and still deduplicated.
    async fn reset_state(&self, source_id: &SignalSourceId) -> Result<(), StorageError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_id_accepts_only_the_documented_alphabet() {
        assert!(SignalSourceId::new("release-notes_feed-1").is_ok());
        for bad in ["", "Upper", "with space", "a.b", "é"] {
            assert_eq!(
                SignalSourceId::new(bad).unwrap_err(),
                SignalSourceError::InvalidConfig {
                    field: "id",
                    reason: "must match [a-z0-9_-]{1,64}".to_string(),
                }
            );
        }
        let too_long = "a".repeat(SignalSourceId::MAX_LEN + 1);
        assert!(SignalSourceId::new(&too_long).is_err());
        assert!(SignalSourceId::new(&"a".repeat(SignalSourceId::MAX_LEN)).is_ok());
    }

    #[test]
    fn kind_round_trips_through_its_wire_name() {
        for kind in [SignalSourceKind::Directory, SignalSourceKind::Feed] {
            assert_eq!(SignalSourceKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(SignalSourceKind::parse("rss"), None);
    }

    #[test]
    fn commit_rejects_fields_that_contradict_its_kind() {
        let mut commit = SignalCommit {
            kind: SignalSourceKind::Feed,
            root: None,
            cursor: SourceCursor::default(),
            feed_url: Some("https://example.com/feed.json".to_string()),
            body_digest: Some([7; 32]),
            last_polled_at_millis: 1,
            files: Vec::new(),
            full_scan: true,
        };
        assert_eq!(commit.validate(), Ok(()));

        let digest = commit.body_digest.take();
        assert_eq!(commit.validate().unwrap_err(), invalid("body_digest"));
        commit.body_digest = digest;

        commit.full_scan = false;
        assert_eq!(commit.validate().unwrap_err(), invalid("full_scan"));
        commit.full_scan = true;

        commit.root = Some("/tmp".to_string());
        assert_eq!(commit.validate().unwrap_err(), invalid("root"));
        commit.root = None;

        commit.files.push(SignalFileState {
            rel_path: "a".to_string(),
            mtime_millis: 0,
            len: 0,
            digest: [0; 32],
        });
        assert_eq!(commit.validate().unwrap_err(), invalid("files"));
    }

    #[test]
    fn poll_exposes_its_cursor_for_both_outcomes() {
        let cursor = SourceCursor::default();
        assert_eq!(
            SourcePoll::Unchanged {
                cursor: cursor.clone(),
                files: Vec::new()
            }
            .cursor(),
            &cursor
        );
        assert_eq!(
            SourcePoll::Changed {
                cursor: cursor.clone(),
                entries: Vec::new(),
                budget_exhausted: false,
                files: Vec::new(),
            }
            .cursor(),
            &cursor
        );
    }
}
