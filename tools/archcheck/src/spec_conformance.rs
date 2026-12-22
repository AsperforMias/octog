// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Spec §3.1 conformance check.
//!
//! The architecture tree in `docs/PROJECT_SPEC.md` §3.1 is a structured, machine-checkable
//! contract: every entry names a repository-relative path and its type (a directory ends with
//! `/`). This check parses that code block and verifies each entry against the checkout.
//!
//! Entries whose trailing comment contains the `[planned]` marker are skipped and counted. The
//! other entries must exist with the declared type; a violation names the spec line number and
//! the path so a drifted document points at the exact line to fix.

use std::path::Path;

const SPEC_PATH: &str = "docs/PROJECT_SPEC.md";
const SECTION_HEADING: &str = "### 3.1 ";
const PLANNED_MARKER: &str = "[planned]";
const REVERSE_SCOPE_START: &str = "src/adapters/";
const REVERSE_SCOPE_END: &str = "src/adapters/mod.rs";
const REVERSE_SCOPE_ALLOWLIST: &[&str] = &[
    "src/adapters/engines",
    "src/adapters/gates",
    "src/adapters/http",
    "src/adapters/mcp",
    "src/adapters/memory",
    "src/adapters/signals",
    "src/adapters/skills",
    "src/adapters/storage",
    "src/adapters/worktree",
];

/// Findings of the spec §3.1 check plus the number of planned entries skipped.
pub(crate) struct Conformance {
    pub(crate) violations: Vec<String>,
    pub(crate) planned_skipped: usize,
}

/// Validates the §3.1 path tree of `root/docs/PROJECT_SPEC.md` against the filesystem.
pub(crate) fn check(root: &Path) -> Conformance {
    let mut result = Conformance {
        violations: Vec::new(),
        planned_skipped: 0,
    };
    let spec = root.join(SPEC_PATH);
    let text = match std::fs::read_to_string(&spec) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            result
                .violations
                .push(format!("{SPEC_PATH}: spec file not found"));
            return result;
        }
        Err(_) => {
            result
                .violations
                .push(format!("{SPEC_PATH}: spec file cannot be read"));
            return result;
        }
    };

    let lines: Vec<&str> = text.lines().collect();
    let Some(heading_index) = lines
        .iter()
        .position(|line| line.trim_start().starts_with(SECTION_HEADING))
    else {
        result
            .violations
            .push(format!("{SPEC_PATH}: section 3.1 heading not found"));
        return result;
    };

    let Some(fence_open) = lines[heading_index + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with("```"))
        .map(|offset| heading_index + 1 + offset)
    else {
        result.violations.push(format!(
            "{SPEC_PATH}:{}: section 3.1 code block not found",
            heading_index + 1
        ));
        return result;
    };

    let Some(fence_close) = lines[fence_open + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with("```"))
        .map(|offset| fence_open + 1 + offset)
    else {
        result.violations.push(format!(
            "{SPEC_PATH}:{}: section 3.1 code block is not closed",
            fence_open + 1
        ));
        return result;
    };

    let body = &lines[fence_open + 1..fence_close];
    let first_line = fence_open + 2;
    let mut ancestors: Vec<String> = Vec::new();
    let mut entries = 0usize;
    let mut in_reverse_scope = false;
    let mut spec_adapter_children: Vec<String> = Vec::new();

    for (offset, raw) in body.iter().enumerate() {
        let line_no = first_line + offset;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "│" || trimmed == "octog/" {
            continue;
        }

        let Some((branch_at, branch_len)) = find_branch(raw) else {
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: malformed spec tree line: expected `├── ` or `└── `"
            ));
            continue;
        };
        let prefix = &raw[..branch_at];
        let depth_width = prefix.chars().count();
        if depth_width % 4 != 0 || !prefix.chars().all(|ch| ch == ' ' || ch == '│') {
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: malformed spec tree indentation: `{prefix}`"
            ));
            continue;
        }

        let depth = depth_width / 4;
        if ancestors.len() < depth {
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: malformed spec tree: entry has no parent at depth {depth}"
            ));
            continue;
        }
        ancestors.truncate(depth);

        let rest = &raw[branch_at + branch_len..];
        let (item, comment) = match rest.split_once('#') {
            Some((item, comment)) => (item, comment),
            None => (rest, ""),
        };
        let Some(name) = item.split_whitespace().next() else {
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: malformed spec tree entry: missing path"
            ));
            continue;
        };

        let is_dir = name.ends_with('/');
        let segment = name.trim_end_matches('/');
        if segment.is_empty() || segment.contains('/') {
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: malformed spec tree entry: invalid path `{name}`"
            ));
            continue;
        }

        entries += 1;

        let relative = if ancestors.is_empty() {
            segment.to_string()
        } else {
            format!("{}/{}", ancestors.join("/"), segment)
        };
        if is_dir {
            ancestors.push(segment.to_string());
        }
        if relative == REVERSE_SCOPE_START.trim_end_matches('/') {
            in_reverse_scope = true;
        } else if relative == REVERSE_SCOPE_END.trim_end_matches('/') {
            in_reverse_scope = false;
        }

        if in_reverse_scope && depth == 2 {
            spec_adapter_children.push(segment.to_string());
        }

        if comment
            .split_whitespace()
            .any(|token| token == PLANNED_MARKER)
        {
            result.planned_skipped += 1;
            continue;
        }

        let declared = if is_dir { "directory" } else { "file" };
        let actual = root.join(&relative);
        let metadata = match std::fs::metadata(&actual) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if is_dir {
                    let with_extension = format!("{relative}.rs");
                    if root.join(&with_extension).is_file() {
                        result.violations.push(format!(
                            "{SPEC_PATH}:{line_no}: spec §3.1 type mismatch: `{relative}` is declared as a directory but the actual path is `{with_extension}` (a file)"
                        ));
                        continue;
                    }
                }
                result.violations.push(format!(
                    "{SPEC_PATH}:{line_no}: spec §3.1 path does not exist: `{relative}` (declared as a {declared})"
                ));
                continue;
            }
            Err(_) => {
                result.violations.push(format!(
                    "{SPEC_PATH}:{line_no}: spec §3.1 path cannot be inspected: `{relative}`"
                ));
                continue;
            }
        };
        if metadata.is_dir() != is_dir {
            let actual_kind = if metadata.is_dir() {
                "a directory"
            } else {
                "a file"
            };
            result.violations.push(format!(
                "{SPEC_PATH}:{line_no}: spec §3.1 type mismatch: `{relative}` is declared as a {declared} but is {actual_kind}"
            ));
        }
    }

    if entries == 0 {
        result.violations.push(format!(
            "{SPEC_PATH}:{}: spec §3.1 tree lists no paths",
            heading_index + 1
        ));
    }

    if root.join(REVERSE_SCOPE_START).is_dir() && root.join(REVERSE_SCOPE_END).is_file() {
        let mut actual_children: Vec<String> = std::fs::read_dir(root.join(REVERSE_SCOPE_START))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        actual_children.sort();

        for child in actual_children {
            let relative = format!("{REVERSE_SCOPE_START}{child}");
            if REVERSE_SCOPE_ALLOWLIST.contains(&relative.as_str()) {
                continue;
            }
            if !spec_adapter_children
                .iter()
                .any(|entry| entry == &child || entry == child.trim_end_matches('/'))
            {
                result.violations.push(format!(
                    "{SPEC_PATH}:{}: actual adapter directory `{relative}` is not listed in spec §3.1 or the reverse-scope allowlist",
                    fence_open + 2
                ));
            }
        }
    }

    result
}

/// Position and byte length of the first tree branch marker on a line.
fn find_branch(line: &str) -> Option<(usize, usize)> {
    for marker in ["├── ", "└── "] {
        if let Some(index) = line.find(marker) {
            return Some((index, marker.len()));
        }
    }
    None
}
