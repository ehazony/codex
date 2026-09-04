# Forge Codex Fork Changelog

This file tracks fork-specific changes and the reasons for each change.

## 2026-09-04
- Added one-shot `CODEX_AUTH_FD` loading backed by process memory (reason: keep lane-runner ChatGPT credentials inaccessible to generated tool commands and avoid creating `auth.json`).

## 2026-01-19
- Added `select_skill` to tool list expectations in unit/integration tests (reason: tool is always registered, tests were stale).
- Switched Forge Flow config + credentials to repo-local `./.forge-flow/` paths (reason: reduce global conflicts and keep fork config per-repo).
- Added ADC fallback for Forge Flow auth via `~/.config/gcloud/application_default_credentials.json` (reason: unblock auth without requiring a device‑flow OAuth client ID).
- Validation: Firebase smoke test passed for `forgeflows-demo`; codex-core tests pass locally except the seatbelt python prompt test (sandbox blocks python cache on this host).
- E2E CLI run: skill event + bundle + CU cache produced; Forge Flow device flow failed with 401 until a device‑flow OAuth client ID is configured.

## 2026-01-18
- Added explicit + implicit skill selection hooks and skill event buffering (reason: track skill usage for monitoring).
- Added skill bundle hashing + bundle capture (reason: persist deterministic skill versions for uploads).
- Added CU id/title generation + CU cache persistence (reason: track conversations as CUs).
- Implemented Firebase REST startup sync for skill events, bundles, and CU cache (reason: push/pull usage data on CLI startup).
- Added bounded retry/backoff for Firebase REST calls (reason: handle transient network failures).
