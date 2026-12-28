# MeshDesk Agent Guide

## Issue Tracker, Triage & Domain Docs

- **Issue tracker**: GitHub Issues on `adamhebrew/meshdesk` via `gh` CLI (`docs/agents/issue-tracker.md`).
- **Triage labels**: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix` (`docs/agents/triage-labels.md`).
- **Domain vocabulary & ADRs**: Read `GLOSSARY.md` and relevant `docs/adr/*.md` before designing changes (`docs/agents/domain.md`).

## Local Pre-Check & Remote CI (Mandatory)

- **No local Rust toolchain assumed**: Use GitHub Actions (`CI Gate` in `.github/workflows/ci.yml`) as the authoritative three-platform Rust compile, strict Clippy (`-D warnings`), and test environment.
- **Zero-compile local pre-checks before every push**:
  1. `./scripts/check_module_limits.sh` (production line limits, ratchet baseline & layer isolation)
  2. `python3 deploy/relay/build_standalone_compose.py && git diff --exit-code deploy/relay/docker-compose.yml`
  3. `python3 -B -m unittest discover -s deploy/relay -p 'test_*.py' -v`
- **CI workflow discipline**: Work on a feature/fix branch (`feat/<topic>`, `fix/<topic>`, or `chore/<topic>`), trigger `CI Gate` (`gh workflow run ci.yml --ref <branch> -f target=all`), inspect failures via `gh run view <RUN_ID> --log-failed`, batch all cross-platform fixes per round, and merge to `main` only after all required `CI Gate` jobs pass (`conclusion == "success"`).

## Documentation Sync (Mandatory)

Follow `docs/DOCS_POLICY.md` as the single source of truth:
- **Tier 1** (`cargo test --workspace` `doc_contract_tests`, non-exempt): CLI flags, `MESHDESK_*` env vars, `meshdesk.toml.example`, viewer hotkeys, ADR index, and stale-term regression guards.
- **Tier 2** (`Docs Sync Gate` in `.github/workflows/docs-check.yml`): `meshdesk-proto`, `meshdesk-transport/src/config.rs`, `deploy/relay/**`, `packaging/**`, or `feat:` changes under `crates/meshdesk/src/**` require updating the mapped doc (`README.md`, `GLOSSARY.md`, `docs/USAGE.md`, `docs/RELAY_DEPLOYMENT.md`, or `meshdesk.toml.example`), or an explicit non-commented `Docs-Exempt: <concrete reason>` in the PR body or commit trailer.
