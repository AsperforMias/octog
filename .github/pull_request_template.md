<!--
PR titles and bodies are written in English, including the checklist below and the commit
messages in the branch. See the language rules in AGENTS.md.
-->

# Which issue, spec section or RFC does this PR close?

<!--
Link the related issue or RFC using GitHub syntax, e.g. `Closes #123`.
For design changes, cite the spec section from docs/PROJECT_SPEC.md
(for example `spec §9.3`). Substantial design changes need an RFC under docs/rfcs.
-->

Closes #

# Rationale for this change

<!-- Explain why this change is needed. A short summary is enough if the linked issue or RFC already explains it. -->

# What changes are included in this PR?

<!-- Summarize behavior, API, docs, and test changes. -->

# Which Phase does this belong to?

<!--
Phase 0..22, per docs/PROJECT_SPEC.md §16. A PR must not implement work belonging to a
later phase than the one currently accepted. Say so if it does.
-->

# Are there any user-facing changes?

<!--
Call out changes to public APIs, persisted formats, CLI flags, config, or security behavior.
Update docs/PROJECT_SPEC.md and relevant active documentation when a constraint or cross-reference moves.
-->

# Design contract check

<!-- For changes touching state, locking, approval, persistence or tools. Delete if not applicable. -->

- [ ] State transitions only use legal edges from `domain/task_fsm.rs`; illegal transitions return domain errors.
- [ ] Task status, `task_events` and `outbox` commit in one `BEGIN IMMEDIATE` transaction; no `pool.begin()` on a write path.
- [ ] Side-effectful calls commit their `operations` row to `Executing` before the call; `Unknown` is never replayed automatically.
- [ ] Approval path releases resource locks; post-approval re-acquire verifies Worktree `HEAD` and consumes the one-shot ticket atomically.
- [ ] `contracts/` gained no infrastructure types (`sqlx`, `rusqlite`, `reqwest`, `rmcp`, `agent_client_protocol`) and no transaction handle.
- [ ] Cancellation propagates through the flow and cleanup order is stated.
- [ ] No credentials, tokens, prompts or model output in logs, events or traces.

# How was this change tested?

<!--
List the commands run and their results, plus tests added or updated.
The fixed phase acceptance commands are in AGENTS.md:

    cargo fmt --all -- --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo test --locked --workspace
    cargo run --locked --quiet -p octog-archcheck

Distinguish real runs from mocks or scripted fixtures.
-->

# AI usage statement

<!-- If AI tools were used to build this PR, describe the tool and model where possible. Otherwise write `Not used`. -->
