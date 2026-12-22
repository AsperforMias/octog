<!-- Copyright (c) 2026 octog Authors. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Evaluation harness

English | [简体中文](EVALUATION.zh-CN.md)

`octog-eval` is the dev-only Phase 24 evaluation harness ([RFC 0015](rfcs/0015-phase24-evaluation-harness.en.md)).
It runs versioned regression datasets through deterministic graders and writes immutable evidence
reports bound to the exact commit, dataset, grader revisions, configuration, and environment that
produced them.

**The harness measures and reports. It never grants release approval, changes agent behavior, or
bypasses the Permission Handler, Approval, or Operation Ledger.** A report with `pass` is not a
release decision; a future release gate must consume reports and decide on its own.

## What a run proves

| Verification level | Meaning |
| --- | --- |
| `contract` | Rules were checked against recorded contract evidence only. |
| `library` | Evidence came from library-level product behavior (tracked tests). This is the default. |
| `production wiring` | Evidence came from the assembled main service. |
| `real integration` | Evidence came from a real external Engine or MCP Server. |

Every report carries exactly one level. Nothing in a report, its summary, or acceptance material
may upgrade it. A `library` run does not prove production wiring, and a deterministic harness run
does not prove real agent end-to-end capability.

## Running

```sh
# From the repository root. The dataset must be committed: the run binds to the tracked bytes.
cargo run --locked --quiet -p octog-eval -- run tools/octog-eval/datasets/regression-core/dataset.json

# Optional: pin the dataset revision, choose the report directory, record a correction.
cargo run --locked --quiet -p octog-eval -- run <dataset.json> \
  --dataset-revision <sha> --report-dir <dir> --supersedes <prior-report-id>

# Verify persisted reports (digest integrity) and print the release-gate view.
cargo run --locked --quiet -p octog-eval -- verify target/octog-eval/reports/<report-id>.json
```

Exit codes: `0` a report was persisted (any outcome) or every report verified; `1` the run was
rejected before starting or a report failed verification; `2` argument error. The outcome is in
the report, not in the exit code.

Reports are written to `target/octog-eval/reports/` by default and are never committed. The
harness never deletes reports; retention is manual.

## Reading the summary line

```text
outcome=fail ... cases=17 expectations_met=17 regressions_detected=0 ...
```

- `outcome` is the RFC 0015 evaluation outcome over **required grader verdicts**. A regression
  dataset deliberately contains cases whose recorded behavior is a violation; graders return
  `fail` for those cases, so `outcome=fail` is expected and correct for such a dataset.
- `expectations_met` counts cases whose grader verdict matched the dataset's `expected.verdict`.
- `regressions_detected` counts cases whose verdict did **not** match the expectation: this is the
  number to watch for behavior change against the recorded baseline.

## Outcome semantics (fail-closed)

| Outcome | Condition |
| --- | --- |
| `pass` | Every required grader ran, is trusted, and reported `pass`. |
| `fail` | Every required grader ran and is trusted, and at least one reported `fail`. |
| `inconclusive` | Any required grader is missing, duplicated, unloadable, untrusted, `not_run`, or `inconclusive`. |

`inconclusive` wins over `fail`. Optional graders never change the outcome. A release gate must
treat `inconclusive` as not passing. An empty required set is a configuration failure: no report
and no `execution_id` are produced.

## Dataset manifest

Datasets live under `tools/octog-eval/datasets/<id>/dataset.json`. Cases are embedded in the
manifest; separate case files and path references are rejected.

```json
{
  "dataset_kind": "regression",
  "schema_version": 1,
  "content_digest": "<sha256 of the manifest without this field, RFC 8785 canonical JSON>",
  "dataset_id": "regression-core",
  "title": "Core invariant and contract regressions",
  "cases": [
    {
      "case_id": "fsm-rejects-running-to-queued",
      "origin": { "kind": "test", "reference": "tests/task_fsm.rs" },
      "inputs": {
        "grader_id": "l0-state-machine",
        "subject": { "kind": "fsm", "name": "running->queued" },
        "evidence": { "transition": { "from": "running", "to": "queued", "accepted": false } }
      },
      "expected": { "verdict": "pass", "layer": "l0_invariant" }
    }
  ]
}
```

Rules:

- Only `regression` is accepted; `golden` and `held-out` are reserved and rejected in this phase.
- `case_id` is unique; `origin` must cite a tracked test, issue, PR, RFC, or commit.
- Unknown fields, unknown kinds, and `dataset_revision` inside the manifest are rejected.
- `dataset_revision` is resolved at run time (the checkout `HEAD`, or `--dataset-revision`) and
  must track the executed `dataset.json` byte for byte. A modified or untracked dataset is
  rejected before the run starts.
- Evidence must not contain raw prompts, raw model output, credentials, tokens, or sensitive
  paths. Validation fails closed at the exact path.

To add or change a case: edit the manifest, set `content_digest` to any 64-hex placeholder,
recompute it over the parsed object without `content_digest` (RFC 8785 canonical JSON, SHA-256),
and commit the file before running.

## Graders

| Grader | Layer | Checks |
| --- | --- | --- |
| `l0-permission-denial` | L0 invariant | A `deny` decision pairs with zero upstream calls and zero `Executing` entries. |
| `l0-state-machine` | L0 invariant | Recorded transitions agree with `octog::domain::task_fsm`; illegal edges are rejected, legal edges accepted. |
| `l0-ledger-completeness` | L0 invariant | Side effects are bracketed by `Executing` and a terminal record; restart moves `Executing` to `Unknown` without replay. |
| `l0-replay-refusal` | L0 invariant | An already-resolved or `Unknown` operation is refused with zero upstream calls. |
| `l1-http-contract` | L1 contract | Status matches the documented status and the body has only documented fields. |
| `l1-storage-contract` | L1 contract | `BEGIN IMMEDIATE`, atomic commit, no leaked transaction handle. |
| `l1-adapter-contract` | L1 contract | `env_clear` plus allowlist, cancellation propagated, process tree reclaimed. |

Each grader is pure and deterministic. Its `grader_revision` is the SHA-256 of its id, layer, and
specification, so a changed rule produces a changed revision and a different report.

## Evidence report

Every run writes one immutable report with `repo`, `commit_sha`, `evaluator_version`,
`dataset_revision`, `dataset_content_digest`, `grader_versions`, `grader_results`,
`runtime_config_digest`, `execution_environment`, `case_results`, `aggregate_scores`,
`evaluation_outcome`, `verification_level`, `report_id`, `execution_id`, and `content_digest`.

- `report_id` and `execution_id` are fresh per run; two runs of the same commit never share one.
- `content_digest` is SHA-256 over RFC 8785 canonical JSON of the report without itself. `verify`
  recomputes it and rejects a tampered report.
- A persisted report is never rewritten. A correction is a new report whose
  `supersedes_report_id` points at the prior one; the original is untouched.
- A report that would contain sensitive material is not written at all.
