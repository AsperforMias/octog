// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Platforms without a directory implementation: construction fails closed.

use async_trait::async_trait;

use super::{DirectoryLimits, ScanCounters};
use crate::contracts::signals::{
    BlockingSignalSourcePort, SignalSourceError, SignalSourceId, SignalSourcePort, SourceCursor,
    SourcePoll,
};

/// A directory source cannot exist on this platform; the type is a placeholder.
#[derive(Debug, Clone)]
pub struct DirectorySource {
    _private: std::convert::Infallible,
}

impl DirectorySource {
    /// No instance can be constructed on this platform.
    pub fn source_id(&self) -> &SignalSourceId {
        match self._private {}
    }

    /// No instance can be constructed on this platform.
    pub fn root(&self) -> &str {
        match self._private {}
    }

    /// No instance can be constructed on this platform.
    pub fn limits(&self) -> &DirectoryLimits {
        match self._private {}
    }

    /// No instance can be constructed on this platform.
    pub fn counters(&self) -> ScanCounters {
        match self._private {}
    }

    /// No instance can be constructed on this platform.
    pub fn scan(&self, _cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        match self._private {}
    }
}

#[async_trait]
impl SignalSourcePort for DirectorySource {
    /// Always `InvalidConfig`; no instance can be constructed here.
    async fn poll(&self, _cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        Err(unsupported())
    }
}

impl BlockingSignalSourcePort for DirectorySource {
    fn poll_blocking(
        &self,
        _cursor: Option<&SourceCursor>,
        _is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SourcePoll, SignalSourceError> {
        Err(unsupported())
    }
}

fn unsupported() -> SignalSourceError {
    SignalSourceError::InvalidConfig {
        field: "root",
        reason: "directory sources are unsupported on this platform".to_string(),
    }
}

/// Configuration of a directory source; construction always fails on this platform.
#[derive(Debug)]
pub struct DirectorySourceConfig;

impl DirectorySourceConfig {
    /// Returns `InvalidConfig` naming `root`.
    pub fn new(
        _source_id: &str,
        _root: &str,
        limits: DirectoryLimits,
    ) -> Result<Self, SignalSourceError> {
        limits.validate()?;
        Err(unsupported())
    }

    /// Always `InvalidConfig`; the signature matches the supported platforms.
    pub fn build(self) -> Result<DirectorySource, SignalSourceError> {
        Err(unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_platform_directory_source_is_invalid_config() {
        let error =
            DirectorySourceConfig::new("inbox", "/inbox", DirectoryLimits::default()).unwrap_err();
        assert_eq!(error, unsupported());
    }
}
