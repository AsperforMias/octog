---
title: "RFC 0293: Product Rename — One Name, octog"
description: "Rename proposal: the repository, product, crates, binaries, environment variables, tokens and metrics all use the single name octog, with no old name and no compatibility alias."
---

[简体中文](0293-product-rename-octog.md) | English

- Proposal Name: `product_rename_octog`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#293](https://github.com/octog/octog/pull/293)

# Summary

The repository already lives at `octog/octog`, but the product itself still carries the old name: the root
package and binary, `*-supervisor`, `*-archcheck`, the environment variable prefix, the default data
directory, the Scoped Token prefix, the Prometheus metric names, `[workspace.metadata.*]`, the copyright
headers and every document. This RFC unifies all of them under **octog** in one step and provides no
compatibility alias for the old name.

# Motivation

- One repository, one name. When two names appear in code, docs, issues, PRs, logs and metrics, readers must
  first work out which one means the repository and which one the product; AI hosts and new contributors get
  this wrong most often.
- The old name no longer corresponds to any existing organisation or repository, so keeping it only produces
  links to addresses that do not exist.
- A compatibility alias keeps two names alive indefinitely, which contradicts the goal above. No external
  deployment currently needs a migration path.

# Proposal

| Object | Old name | New name |
| --- | --- | --- |
| Root package / library / binary | `nature` | `octog` |
| Isolated crate and binary | `nature-supervisor` / `nature_supervisor` | `octog-supervisor` / `octog_supervisor` |
| Architecture gate binary | `nature-archcheck` | `octog-archcheck` |
| Environment variable prefix | `NATURE_` | `OCTOG_` |
| Default data directory | `~/.nature/workspace` | `~/.octog/workspace` |
| Example configuration | `config/nature.example.env` | `config/octog.example.env` |
| Scoped Token prefix | `nature_scoped_` | `octog_scoped_` |
| Prometheus metric name prefix | `nature_` | `octog_` |
| Workspace metadata table | `[workspace.metadata.nature]` | `[workspace.metadata.octog]` |
| Copyright headers and NOTICE | `nature Authors` | `octog Authors` |
| MCP `_meta` auth key and server implementation name | `io.nature/authToken`, `nature-mcp` | `io.octog/authToken`, `octog-mcp` |
| Client name sent to ACP agents | `nature` | `octog` |
| Database file and data directory lease file | `nature.db`, `nature.lock` | `octog.db`, `octog.lock` |
| Signing domain of retention audit cursors | `nature:retention-audit-cursor:` | `octog:retention-audit-cursor:` |
| Skill audit commit author and config directory inside managed repositories | `nature <nature@localhost>`, `.nature/` | `octog <octog@localhost>`, `.octog/` |
| Supervisor default rebuild command | `-p nature` | `-p octog` |
| Crate directories in archcheck fixtures | `crates/nature-core`, `crates/nature-supervisor` | `crates/octog-core`, `crates/octog-supervisor` |
| Business crate name in the supervisor isolation rule (R2) | `nature-core` | `octog-core` |

Rules:

1. Rename only, no behaviour change: module structure, APIs, state machines, gate rules and test semantics stay
   as they are.
2. No compatibility for the old name: old environment variables are not read, old token prefixes are rejected,
   the old data directory is not migrated.
3. archcheck fixtures and expected outputs are renamed together and are still compared byte-for-byte against
   the real binary; expected output is never written by hand.
4. Names in historical RFCs, the CHANGELOG and fixtures are changed to the current names as well; they
   describe the same objects, and the old name is not kept.

# Breaking Changes

- Existing deployments must change environment variables, binary paths, data directory paths and monitoring
  queries together; every Scoped Token with the old prefix becomes invalid.
- `cargo run -p nature`, `cargo run -p nature-archcheck` and similar commands use the new crate names.
- MCP clients must send `io.octog/authToken`; inside the data directory `nature.db` / `nature.lock` must be
  renamed to `octog.db` / `octog.lock` (or the data directory migrated); in-flight retention audit cursors are
  invalid and start over; a Supervisor configuration that hard-codes `-p nature` must use `-p octog`.

# Alternatives

- **Docs only, code keeps the old name**: #292 showed that this leaves two names in the repository and solves
  nothing.
- **Keep a `NATURE_*` alias for one release**: needs configuration merging logic and a removal plan, while no
  external deployment needs migrating. Zero benefit, and a piece of code that must be deleted later.

# Verification

- After the rename, `rg -i 'nature|dubbogo'` over tracked files returns 0 hits.
- fmt, clippy, workspace tests, archcheck and its fixture tests pass; CI is the arbiter.

# Future Evolution

- If external deployments appear, a rename must state its migration steps in an RFC.
