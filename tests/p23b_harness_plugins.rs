// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-B B-06 acceptance: harness plugin discovery vs trust vs enablement (RFC 0006 §2.6 item 3).
//!
//! Every case runs on temporary directories and parses manifests only; no launcher is executed.

use std::path::{Path, PathBuf};

use octog::adapters::engines::acp::descriptor::{Resolution, resolve};
use octog::adapters::engines::acp::plugin::{PluginDiscovery, load};
use octog::contracts::harness::{PluginEnablement, PluginLoadResult};

const GOOD_MANIFEST: &str = "
id: acp:pi
transport: acp-stdio
command: pi
args: [\"--acp\"]
env: [PI_CONFIG_DIR]
aliases: [\"pi\"]
capabilities:
  system_prompt: append
  mcp_injection: true
";

fn write_plugin(root: &Path, source: &str, name: &str, manifest: &str) -> PathBuf {
    let dir = root.join(source).join(name);
    std::fs::create_dir_all(&dir).expect("mkdir plugin");
    std::fs::write(dir.join("plugin.yaml"), manifest).expect("write manifest");
    dir
}

fn discovery(user: Option<&Path>) -> PluginDiscovery {
    PluginDiscovery {
        user_level_dir: user.map(Path::to_path_buf),
        cli_enabled: Vec::new(),
        allowlisted: Vec::new(),
    }
}

fn row<'a>(
    load: &'a octog::adapters::engines::acp::plugin::PluginLoad,
    path: &Path,
) -> &'a octog::contracts::harness::PluginLoadAudit {
    load.audit
        .iter()
        .find(|row| Path::new(&row.source_path) == path)
        .unwrap_or_else(|| panic!("no audit row for {}", path.display()))
}

/// (a) + (b): a good user-level plugin is loaded; a bad one next to it is quarantined and the
/// good one is unaffected.
#[test]
fn b06_a_b_user_level_good_and_bad_plugins() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    let good = write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let bad = write_plugin(
        dir.path(),
        "user/plugins",
        "broken",
        "id: acp:broken\ntransport: acp-stdio\ncommand: \"\"\n",
    );
    let loaded = load(&discovery(Some(&user)));
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(loaded.list()[0].id, "acp:pi");
    assert_eq!(loaded.list()[0].aliases, vec!["pi".to_string()]);
    assert_eq!(
        loaded.list()[0].env_allowlist,
        vec!["PI_CONFIG_DIR".to_string()]
    );
    let good_row = row(&loaded, &good);
    assert_eq!(good_row.result, PluginLoadResult::Loaded);
    assert_eq!(good_row.enabled_by, PluginEnablement::UserLevelDefault);
    assert_eq!(good_row.harness_id, "acp:pi");
    let bad_row = row(&loaded, &bad);
    assert_eq!(bad_row.result, PluginLoadResult::Quarantined);
    assert!(bad_row.reason.contains("command"), "{}", bad_row.reason);
    // (a) is unaffected: the bad plugin did not remove or alter the good one.
    assert!(matches!(
        resolve("pi", &loaded.list()),
        Resolution::Resolved(_)
    ));
}

/// (c1): the same harness id in the workspace dir, not enabled -> not even parsed.
#[test]
fn b06_c1_workspace_plugin_not_enabled_is_not_parsed() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let loaded = load(&discovery(Some(&user)));
    assert_eq!(loaded.list().len(), 1);
    assert!(
        loaded.audit.iter().all(|r| Path::new(&r.source_path) != ws),
        "an unenabled workspace plugin must not appear in the audit"
    );
    assert_eq!(loaded.audit.len(), 1);
}

/// (c2): enabled by the CLI argument -> loaded, audited as `cli-argument`.
#[test]
fn b06_c2_workspace_plugin_enabled_by_cli_argument() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(ws.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    let r = row(&loaded, &ws);
    assert_eq!(r.result, PluginLoadResult::Loaded);
    // Path as configured, not resolved: the temp dir is not canonicalised.
    assert_eq!(r.source_path, ws.display().to_string());
}

/// (c3): enabled by the operator allowlist key -> loaded, audited as `allowlist-key`.
#[test]
fn b06_c3_workspace_plugin_enabled_by_allowlist_key() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.allowlisted.push(ws.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws).enabled_by, PluginEnablement::AllowlistKey);
}

/// (d): id collision between a user-level plugin and an *enabled* workspace plugin -> source
/// priority decides; the loser is not loaded and the conflict is audited with both paths.
#[test]
fn b06_d_source_priority_and_conflict_audit() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    let user_pi = write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let ws_pi = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);

    // Enabled by the allowlist key (priority 2): it wins over the user-level default (3), and
    // the loser is audited with both paths.
    let mut by_allowlist = discovery(Some(&user));
    by_allowlist.allowlisted.push(ws_pi.clone());
    let loaded = load(&by_allowlist);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws_pi).result, PluginLoadResult::Loaded);
    let loser = row(&loaded, &user_pi);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains(&ws_pi.display().to_string()));
    assert!(loser.reason.contains("allowlist-key"));

    // A workspace plugin never wins over a user-level plugin *unless* enabled by (1) or (2);
    // the CLI argument (priority 1) does win over the user-level default (priority 3).
    let mut by_cli = discovery(Some(&user));
    by_cli.cli_enabled.push(ws_pi.clone());
    let loaded = load(&by_cli);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws_pi).result, PluginLoadResult::Loaded);
    assert_eq!(row(&loaded, &user_pi).result, PluginLoadResult::Quarantined);
}

/// (e): the same harness id enabled by both the CLI argument and the allowlist key -> the CLI
/// argument wins and is audited.
#[test]
fn b06_e_cli_argument_wins_over_allowlist_key() {
    let dir = tempfile::TempDir::new().expect("temp");
    let a = write_plugin(dir.path(), "agent/.octog/plugins", "pi-a", GOOD_MANIFEST);
    let b = write_plugin(dir.path(), "agent/.octog/plugins", "pi-b", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(a.clone());
    discovery.allowlisted.push(b.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &a).result, PluginLoadResult::Loaded);
    assert_eq!(row(&loaded, &a).enabled_by, PluginEnablement::CliArgument);
    assert_eq!(row(&loaded, &b).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &b).reason.contains("cli-argument"));
    // Readiness sees the winning source only.
    assert_eq!(
        loaded.descriptors.keys().collect::<Vec<_>>(),
        vec!["acp:pi"]
    );
}

/// A plugin may not declare an MCP transport or servers (RFC 0006 D0 / §1.4).
#[test]
fn plugin_manifest_rejects_mcp_and_non_acp_transport() {
    let dir = tempfile::TempDir::new().expect("temp");
    let mcp = write_plugin(
        dir.path(),
        "user/plugins",
        "mcp",
        "id: acp:x\ntransport: acp-stdio\ncommand: x\nmcp: [{name: fs}]\n",
    );
    let transport = write_plugin(
        dir.path(),
        "user/plugins",
        "ws",
        "id: acp:y\ntransport: websocket\ncommand: y\n",
    );
    let user = dir.path().join("user/plugins");
    let loaded = load(&discovery(Some(&user)));
    assert!(loaded.list().is_empty());
    assert!(
        row(&loaded, &mcp).reason.contains("unknown field `mcp`"),
        "{}",
        row(&loaded, &mcp).reason
    );
    assert!(row(&loaded, &transport).reason.contains("transport"));
}

/// An enabled workspace plugin that is *also* bad is quarantined like any other: a higher-priority
/// source is not a trust upgrade (RFC 0006 §2.6 item 3).
#[test]
fn enabled_workspace_plugin_still_goes_through_validation() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(
        dir.path(),
        "agent/.octog/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\nyolo: true\n",
    );
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(ws.clone());
    let loaded = load(&discovery);
    assert!(loaded.list().is_empty());
    assert_eq!(row(&loaded, &ws).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &ws).reason.contains("yolo"));
}
