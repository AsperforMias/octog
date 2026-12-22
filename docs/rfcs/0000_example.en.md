---
title: "RFC 0000: Proposal template"
description: "RFC template: proposal summary, motivation, technical design, alternatives and open questions."
---

English | [简体中文](0000_example.md)

- Proposal Name: (a unique identifier, for example `my_awesome_feature`)
- Start Date: (today's date, YYYY-MM-DD)
- RFC PR: [octog/octog#0000](https://github.com/octog/octog/pull/0000)

# Summary

One paragraph explaining the proposal.

# Motivation

Why do this? Which scenarios does it support? What outcome is expected? If it touches design
constraints of the project (personal terminal / single-organization service, personal
interactive / unattended mode), state them here.

# Guide-level explanation

Explain the proposal to users and contributors as if it had already landed:

- introduce the new named concepts;
- explain the feature mainly through examples;
- explain how users should understand and use it;
- include migration guidance, warnings or error messages where applicable;
- explain how existing and new users differ, where applicable.

# Reference-level explanation

The technical part of the RFC. Write it in enough detail that:

- its interaction with existing features is clear;
- the implementation path is clear;
- important edge cases are covered by examples;
- compatibility, persistence and API impact are explicit.

Return to the guide-level examples and explain how the detailed design supports them. Where
execution boundaries are involved, state explicitly: run mode, owner of the facts, permission
enforcement points and bypass paths, fencing of stale executions, `unknown` reconciliation,
Workspace lifecycle, credential sources, and the actual visibility of events and telemetry.

# Drawbacks

Why should this not be done?

# Rationale and alternatives

- Why is this the best of the alternatives?
- Which designs were considered?
- Why were those not chosen?
- What is the impact of not doing this?

# Prior art

Discuss related work inside the project, in adjacent tools, or in other communities. If there
is no precedent, say so honestly; a new design can still be valuable.

# Unresolved questions

- Which parts must be resolved before this RFC merges?
- Which related questions are intentionally out of scope?
- Which follow-up decisions may need their own RFC?

# Future possibilities

Describe natural extensions of the proposal and their potential impact on the roadmap. This
section holds ideas that are useful but outside the acceptance scope of this RFC.
