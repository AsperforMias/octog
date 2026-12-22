---
title: "RFC 0015: Phase 24 — Evaluation Harness and Acceptance Evidence Contract"
description: "Phase 24 proposal: a dev-only evaluation harness with regression datasets, deterministic L0/L1 graders, immutable provenance-bound evidence reports, fail-closed outcomes, and an explicit separation between evaluation results and release decisions."
---

English | [简体中文](0015-phase24-evaluation-harness.md)

- Proposal Name: `phase24_evaluation_harness_and_acceptance_evidence`
- Start Date: 2026-12-22
- RFC PR: [octog/octog#15](https://github.com/octog/octog/pull/15)
- Design Discussion: [octog/octog/discussions/7](https://github.com/octog/octog/discussions/7)

# Summary

This RFC defines **Phase 24**: an independent, dev-only evaluation harness (`tools/octog-eval`) that
runs versioned regression datasets through deterministic graders and produces immutable evidence
reports bound to exact provenance. The harness measures and reports; it never grants release
approval, modifies agent behavior, bypasses existing governance, or adds a production runtime
dependency. A future quality gate, if any, must consume these reports and decide independently.

This RFC carries its spec revision in the same PR (spec §15.2, §16, and §17). Merging it defines
the contract; it does not schedule, implement, or accept Phase 24, and it does not change the
current dependency phase.

# Motivation

Phase 22 provides strong structural and security gates, but no machine-readable layer that proves
agent behavior on realistic inputs and binds that evidence to the exact code, dataset, grader,
configuration, and environment that produced it. Current facts, verified at `main@941f42c`:

| Concept | Status | Evidence |
| --- | --- | --- |
| Permissions, approval, side-effect ledger, fail-closed recovery | Covered | `src/kernel/permission.rs`; spec §10 / §11.5 |
| Outbox and quiet-by-default notification | Covered | `src/runtime/outbox_publisher.rs`, `src/runtime/notice_worker.rs`; defaults at `src/runtime/notification_policy.rs:43-45` |
| Structural/security certificate | Covered | `tools/archcheck`, CI gates, spec §17, 56 test files, 14 migrations |
| Durable follow-up timer | Not covered | `src/runtime/signal_monitor.rs:25` uses a fixed `300_000` ms poll; no durable timer store in `migrations/` |
| Run-trigger event inbox | Different semantics | `src/adapters/http/inbox_api.rs:27` is a notice inbox, not a run-trigger inbox |
| Evaluation datasets, graders, shadow mode, evidence reports | Absent | No golden-dataset, grader, shadow-eval, hill-climbing, rubric, or eval-dataset implementation |

RFC 0006 defines the Phase 23 contract but Phase 23 is not implemented or accepted; root
`Cargo.toml` remains `phase = 22`. This proposal therefore targets **Phase 24** and must not enter
the delivery order before Phase 23 completes its own gate.

# Goals / Non-goals

## Goals

- A dev-only harness under `tools/octog-eval`, outside the product dependency allowlist.
- Deterministic **L0 invariant** and **L1 contract** graders only in the first slice.
- A **Regression Dataset** seeded from real past failures, issue reproductions, and fixed defects.
- Immutable evidence reports with unique identity, content integrity, exact provenance, and one
  explicit verification-level label.
- Fail-closed outcome semantics, including `inconclusive`.
- A clean boundary: evaluation reports facts; release and evolution gates decide.

## Non-goals

- No production runtime interface, evaluation state, production database migration, HTTP entry
  point, or new runtime mode.
- No Golden Dataset or Held-out Dataset in the first slice; these are separate future artifacts.
- No LLM-as-a-judge in the first slice, and never as the sole acceptance authority.
- No hill climbing, automatic optimization, or any closed loop that edits prompts, skills, tools,
  or core behavior.
- No Runtime Shadow Mode in the first slice; any later shadow path is harness-only over dry-run
  adapters and the existing fail-closed tool boundary.
- No durable timers and no run-trigger event inbox; those remain separate designs.
- No claim that deterministic harness results prove real agent end-to-end production capability.

# Decisions

- **D1 — Placement**: `tools/octog-eval` is a workspace tool crate. Tool crates are not product
  crates and remain outside the product dependency allowlist (AGENTS.md, “Boundary rules”).
- **D2 — Datasets**: the first dataset class is **Regression**. `Golden` (representative quality
  baseline) and `Held-out` (untouched validation) are explicitly reserved names and are not part
  of this RFC's acceptance. A regression case must cite its origin (test, issue, or fixed defect)
  or it fails validation. Fixtures are sanitized before inclusion.
- **D3 — Graders**: P0 ships two deterministic layers. **L0 invariants** check permission denial,
  forbidden side effects, state-machine legality, ledger completeness, restart uncertainty, and
  replay refusal. **L1 contracts** check HTTP, FSM, storage, and adapter behavior against public
  contracts. Each grader is pure, versioned, and reports its own revision.
- **D4 — Outcome**: `evaluation_outcome` is `pass`, `fail`, or `inconclusive`, fail-closed.
  Release approval is a separate decision made by a Release Gate consuming the report.
- **D5 — Evidence**: every report is immutable and carries the schema below. Sensitive-data rules
  apply to datasets and reports equally.
- **D6 — Phase path**: Phase 24 follows the normal phase gates after Phase 23. The dependency
  phase and archcheck allowlist are not changed by this RFC because this RFC does not implement
  the phase or introduce dependencies. The harness reuses already-allowed dependencies in its own
  tool manifest.

# Contract

## Dataset schema

Datasets live under `tools/octog-eval/datasets/` and are versioned by Git. Each dataset is one
immutable manifest file named `dataset.json`; cases are embedded in that file, not stored as
separate case files or referenced by path. This is the only supported layout in this phase. The
manifest contains semantic content only:

- `dataset_kind`: `regression` (Golden / Held-out are rejected in this phase).
- `schema_version`: integer, currently `1`; unknown fields and unknown kinds fail validation.
- `content_digest`: SHA-256 over the canonical JSON serialization of the manifest and case list,
  excluding `content_digest` from its own input.
- `cases`: the ordered embedded case list, each with `case_id`, `origin`, `inputs`, and `expected`.

`dataset_revision` is not a manifest field. A manifest cannot contain the SHA of the commit that
contains that manifest without a circular dependency. Instead, the harness resolves
`dataset_revision` at run time from the containing Git checkout or an explicit argument, verifies
that the resolved commit exists and tracks `dataset.json` byte-identical to the manifest being
executed, and records the resolved value in the Evidence Report.

`case_id` is unique within the dataset. `origin` must reference an existing tracked test,
issue, PR, RFC, or commit. Inputs and expectations must not contain raw prompts, raw model output,
credentials, tokens, or sensitive paths; validation is fail-closed when sanitization cannot prove
an artifact safe.

Content identity and Git identity are therefore distinct: `content_digest` identifies semantic
content, while `dataset_revision` identifies the Git commit supplied by the run. Digest mismatch,
a missing or ambiguous revision, an untracked or modified dataset, or a revision whose tracked
`dataset.json` differs from the executed manifest all fail validation before an evaluation run
starts.

The dataset digest payload is the complete parsed `dataset.json` object after removing
`content_digest`, with its embedded `cases` array in encoded order. Case file paths, filesystem
metadata, source JSON formatting, and source object-key ordering are not digest input. There is no
separate case-file set to verify.

## Grader interface

Each grader declares:

- `grader_id`: stable identifier within the harness.
- `grader_revision`: content digest of the grader implementation and its specification.
- `layer`: `l0_invariant` or `l1_contract`; other layers are rejected in this phase.
- `required`: whether the outcome depends on it.

Graders receive the case, the captured execution result, and a read-only context. They return a
deterministic verdict (`pass` / `fail` / `inconclusive`) with a structured, sanitized reason. A
grader must not mutate the workspace, call external systems, create side effects, or read
credentials.

## Canonical digest convention

Dataset and report `content_digest` values use one convention. The digest input is UTF-8 encoded
output of [RFC 8785 (JSON Canonicalization Scheme, JCS)](https://www.rfc-editor.org/rfc/rfc8785),
with `content_digest` excluded from the payload before canonicalization. The dataset payload is
the complete parsed `dataset.json` object with its embedded `cases` array; the report payload is
the normalized report object. The digest is SHA-256 over those canonical bytes.

Implementations must follow RFC 8785 rather than a provider-specific JSON serializer, including its
recursive object-key ordering, string serialization, and number serialization. In particular,
non-integer numbers use RFC 8785 section 3.2.2.3 (the ECMAScript `Number.prototype.toString`
serialization based on IEEE 754 binary64): a finite number has one shortest round-trip
representation, exponent forms follow the specified threshold, and negative zero serializes as
`0`. Values outside the RFC 8785 data model, including non-finite numbers such as `NaN` or
`Infinity`, must be rejected before digest computation rather than serialized by an
implementation-defined extension.

Dataset and report validation must preserve the expected numeric domain of each field. A producer
must not substitute a numerically equal but differently typed representation to obtain a different
canonical form. Implementations must not hash filesystem metadata or a payload containing the
digest being computed.

## Evidence report schema

Every run writes one immutable report with:

- `repo`
- `commit_sha`
- `evaluator_version`
- `dataset_revision`
- `dataset_content_digest`
- `grader_versions`
- `grader_results`
- `runtime_config_digest`
- `execution_environment`
- `case_results`
- `aggregate_scores`
- `evaluation_outcome`
- `verification_level`
- `report_id`, `execution_id`, `content_digest`

`dataset_version` and `grader_version` values must resolve uniquely to executed content; mutable
labels alone are not evidence. `commit_sha`, dataset, and grader revisions are provenance fields,
never a composite primary key.

Identity rules:

1. `execution_id` is unique per complete run; `case_result_id` is unique per case within its run.
2. `report_id` is unique per immutable report; repeated runs and differing environments or
   configurations never collapse into one identity.
3. `content_digest` covers the complete normalized report payload after sensitive-data filtering,
   excluding `content_digest` itself, under the canonical digest convention.
4. A report is immutable after successful persistence. Reruns create new identities; corrections
   create a new report referencing the prior `report_id` without mutating it.

`grader_results` records every configured grader considered by the run, with `grader_id`,
`grader_revision`, `required`, and `pass` / `fail` / `inconclusive` / `not_run`. `case_results[]`
is a list with `case_result_id`, `case_id`, the captured execution result, per-grader results, and
references to sanitized evidence. `case_result_id` is unique within `execution_id`; `case_id` is
unique within `case_results[]`.

The required-grader set is fixed by a versioned evaluator manifest, whose content digest is part of
`evaluator_version`. The harness must load the complete required set exactly once per run. A
missing, duplicate, unloadable, or untrusted required grader makes the run `inconclusive`. Manifest
validation rejects an empty required set before a run starts; this configuration failure produces
no report or `execution_id`. A `pass` requires every required grader to have run and produced a
trusted `pass`; optional graders may record additional findings without changing this rule.

Outcome precedence is deterministic when required grader results are mixed. If any required grader
is missing, duplicate, unloadable, untrusted, `not_run`, or `inconclusive`, the run is
`inconclusive`, even when another required grader reports `fail`. Otherwise, if every required
grader is trusted and at least one reports `fail`, the run is `fail`. Otherwise, every required
grader must report `pass` for the run to be `pass`. Optional grader results never change these
rules.

Retention rules:

- Default storage is a caller-specified report directory, falling back to
  `target/octog-eval/reports/`; reports are not committed and production storage is not touched.
- The harness never deletes reports implicitly in this phase; local retention is manual.
- Reports must remain retrievable by `report_id`, `execution_id`, and provenance fields for the
  retained lifetime.

Verification-level rules:

- Every report carries exactly one `verification_level` from `contract`, `library`,
  `production wiring`, and `real integration`.
- Report text, summaries, and acceptance material must not upgrade the stated level.

Sensitive-data rules:

- Datasets and reports have the same sensitive-data boundary. Raw prompts, raw model output,
  credentials, tokens, and sensitive paths are rejected or removed before persistence.
- The implementation must define the detector scope and the normalized fields allowed to persist.
- When sanitization cannot prove an artifact safe, persistence fails closed.

Outcome semantics:

- `pass`: all required graders satisfy their requirements.
- `fail`: at least one required grader confirms a violated requirement.
- `inconclusive`: no trustworthy conclusion exists, such as interrupted execution, missing
  required evidence, or an unsatisfied environment requirement.

A Release Gate must treat `inconclusive` as not passing. Evaluation never infers approval from
missing or untrusted evidence, and no Phase 24 deliverable implements a release decision.

## Execution boundary

- Run mode: local development command only; no service, daemon, scheduler, or HTTP entry point.
- Fact owner: the harness owns report files; the product Runtime owns Task, ledger, and approval
  facts and is never written by the harness.
- Permission enforcement: unchanged. The harness reuses existing fail-closed execution paths and
  never bypasses Permission Handler, Approval, or Operation Ledger.
- Side effects: none beyond reading the workspace and writing its own report directory.
- Cancellation is an explicit abort, not an evaluation execution: a cancelled run stops before
  report persistence and records no report or `execution_id`. By contrast, a run that starts and is
  interrupted by a failure, missing required evidence, or an unsatisfied environment is a complete
  execution and persists `inconclusive` under the outcome rules.

# Delivery slices

- **P24-A**: harness skeleton, dataset manifest validation, regression case loading, and
  fail-closed sanitization checks.
- **P24-B**: L0 invariant graders over existing deterministic paths and scripted fixtures.
- **P24-C**: L1 contract graders over public HTTP, FSM, storage, and adapter contracts.
- **P24-D**: evidence report persistence, identity and integrity checks, summary output, and the
  bilingual operations documentation.

Each slice ships with the tests below. Phase 24 acceptance happens only after Phase 23 acceptance
and records exact-SHA evidence in the closing comment of its tracking issue.

# Spec revision

- **§15.2**: add a Phase 24 row — Evaluation Harness; reuses existing Tokio / serde / serde_json /
  sha2 capabilities in a dev-only tool crate; no new product dependency.
- **§16**: add Phase 24 “Evaluation Harness and Acceptance Evidence” after Phase 23, with the
  delivery slices and boundary above; contract defined by this RFC.
- **§17**: add §17.24 with the Phase 24 test matrix below.

# Test matrix

- **T1**: a dataset with an unknown kind, unknown field, duplicate `case_id`, missing origin, or
  failed sanitization is rejected with the exact path. Separate case files and case path references
  are rejected. A canonical-digest vector proves that dataset `content_digest` excludes itself and
  covers the embedded `cases` array in encoded order while ignoring source JSON formatting. A
  manifest containing `dataset_revision` is rejected. A missing or ambiguous `dataset_revision`, an
  untracked or modified dataset, or a resolved commit whose tracked `dataset.json` differs from the
  executed manifest fails validation before a run starts.
- **T2**: Golden and Held-out dataset kinds are rejected in this phase.
- **T3**: an L0 grader detects permission denial, an illegal state transition, a missing ledger
  record, and a replay attempt; each violation yields `fail`.
- **T4**: an L1 grader detects a public HTTP, FSM, storage, or adapter contract violation and
  yields `fail`.
- **T5**: interrupted execution, missing required evidence, and an unsatisfied environment produce
  `inconclusive`; a Release Gate treating `inconclusive` as passing fails the gate test.
- **T5a**: when one required grader returns `fail` and another required grader is missing,
  unloadable, untrusted, `not_run`, or `inconclusive`, the run is `inconclusive`; when all required
  graders are trusted and one returns `fail`, the run is `fail`.
- **T9**: an empty required set fails manifest validation without a report or `execution_id`; a
  missing, duplicate, unloadable, or untrusted required grader after validation produces
  `inconclusive`; every report records the complete grader list and required state.
- **T10**: an explicitly cancelled run persists no report or `execution_id`; a failed run after
  startup persists `inconclusive`.
- **T6**: two runs with the same commit and dataset revision produce two distinct reports;
  `content_digest` changes when report content changes and detects tampering.
- **T7**: a persisted report cannot be mutated by a later run; corrections produce a new report
  referencing the prior `report_id`.
- **T8**: a report containing raw prompt, raw model output, credential, token, or sensitive-path
  material fails persistence; datasets enforce the same rule at validation.

# Drawbacks

The harness adds a tool crate, dataset maintenance work, and a second definition of “passing” that
contributors must distinguish from CI and phase acceptance. Without realistic regression cases it
can degrade into redundant deterministic tests. The evidence contract also deliberately refuses to
answer release questions by itself, which may feel indirect for simple checks.

# Rationale and alternatives

- **Runtime primitive now**: rejected because evaluation needs stable evidence semantics before it
  can justify production state, and a runtime path risks a second side-effect entry point.
- **Phase 23 extension**: rejected because Phase 23 is reserved, unimplemented, and independently
  scoped; coupling the two would block evaluation on orchestration delivery.
- **File-only reports with no identity rules**: rejected because mutable labels and overwrite
  semantics destroy auditability.
- **LLM-as-a-judge first**: rejected for the first slice because nondeterministic verdicts cannot
  anchor fail-closed acceptance and would require a separate trust model.

Keeping evaluation as a dev-only tool with deterministic graders gives auditable evidence at the
smallest possible scope while preserving all existing governance boundaries.

# Prior art

Public agent-engineering guidance commonly separates golden datasets, weighted deterministic
graders, held-out validation, and shadow evaluation from product behavior, and treats release as a
gated decision consuming that evidence. This RFC adopts the transferable structure — explicit
datasets, layered deterministic graders, immutable evidence, fail-closed outcomes — while rejecting
transcript capture, automatic optimization loops, and runtime shadow execution as first-slice
features. The Discussion records the evaluated options and their rejection reasons.

# Unresolved questions

None blocking this RFC. The following are intentionally deferred and require their own RFCs or
follow-up PRs: Golden and Held-out dataset promotion criteria, harness-only shadow evaluation,
durable timers, run-trigger event inbox semantics, and any Release Gate that consumes these
reports.

# Future possibilities

- Golden and Held-out datasets with separate promotion and validation runs.
- Harness-only shadow evaluation over dry-run adapters.
- A Release Gate contract that consumes evidence reports under its own RFC.
- Cross-run comparison and trend reports built on the immutable identity rules.
