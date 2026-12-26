# MeshDesk Agent Guide

## Agent skills

### Issue tracker

GitHub Issues on `adamhebrew/meshdesk` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Five canonical triage roles (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` + `docs/adr/`). See `docs/agents/domain.md`.

## Build & Remote CI Debugging (Mandatory)

- **No local Rust toolchain**: Do not ask the user to run `cargo` locally or waste steps probing for local `cargo`/`rustc`. Use GitHub Actions (`CI Gate` in `.github/workflows/ci.yml`) as the sole authoritative Rust compile, strict Clippy (`-D warnings`), and test environment.
- **Zero-compile local pre-check before every push**:
  1. `python3 deploy/relay/build_standalone_compose.py` (keep `deploy/relay/docker-compose.yml` in sync)
  2. `python3 -B -m unittest discover -s deploy/relay -p 'test_*.py' -v`
  3. Validate `deploy/relay/admin_ui/index.html` inline JS with `node --check`
- **Branch & Squash discipline**: Create a temporary debug branch (`ci-debug/<topic>`), trigger `CI Gate` via Draft PR (`gh pr create --draft`) or `gh workflow run ci.yml --ref <branch>`, inspect failures via `gh run view <RUN_ID> --log-failed`, fix all reported errors across Linux/macOS/Windows in a single batch per round, and squash-merge back to `main` only after all 5 CI Gate jobs pass (`conclusion == "success"`).
