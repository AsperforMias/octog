// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `AnchorStore` over the file system: `<data_dir>/supervisor/stable.json`, written through a
//! temporary file, `sync_all` and an atomic rename (RFC 0269 §5).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::contracts::StableAnchor;
use crate::contracts::{AnchorStore, PortError};

/// Canonical file name below the data directory.
pub const ANCHOR_RELATIVE_PATH: &str = "supervisor/stable.json";

/// The anchor file at a fixed path.
#[derive(Debug, Clone)]
pub struct FileAnchorStore {
    path: PathBuf,
}

impl FileAnchorStore {
    /// `<data_dir>/supervisor/stable.json`.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(ANCHOR_RELATIVE_PATH),
        }
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AnchorStore for FileAnchorStore {
    fn read(&self) -> Result<Option<String>, PortError> {
        match fs::read_to_string(&self.path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(PortError::Io),
        }
    }

    fn write(&self, anchor: &StableAnchor) -> Result<(), PortError> {
        let parent = self.path.parent().ok_or(PortError::Io)?;
        fs::create_dir_all(parent).map_err(|_| PortError::Io)?;
        let mut text = serde_json::to_vec_pretty(anchor).map_err(|_| PortError::Io)?;
        text.push(b'\n');
        let temporary = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let result = (|| {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&text)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &self.path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(match error.kind() {
                std::io::ErrorKind::NotFound => PortError::NotFound,
                _ => PortError::Io,
            });
        }
        Ok(())
    }
}
