# Contributing to Ibis Assistant

Thanks for helping. Ibis Assistant is Apache-2.0; by contributing you agree to
license your work under the same terms.

## Setup

- Rust stable (`rustup`), Node.js 22 for the extension.
- Optional: Docker (team server), Ollama (local AI), SurrealDB (the runtime
  downloads its pinned sidecar automatically).
- Build and test:
  ```bash
  cargo test --workspace
  cd vscode-extension && npm ci && npm test
  node scripts/smoke-plugin.mjs
  ```

## Pull requests

- Keep a PR focused on one change; explain the why in the description.
- Add or update tests. A bug fix needs a regression test; a feature needs a
  happy-path test and the failure mode.
- Do not commit secrets, local paths, customer data or build artifacts.
- The public repository is an append-only projection of the private upstream:
  maintainers squash-merge PRs and sync them back. Do not force-push or rewrite
  `main`.
- By opening a PR you confirm the contribution is yours and can be distributed
  under Apache-2.0.

## Code style

- Rust: `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`.
- TypeScript/JavaScript: the extension's `npm run check` and `npm test`.
- Keep MCP tool names and schemas stable; a contract change updates the
  fixture and the docs in the same PR.

## Security

Never include credentials or memory content in issues, PRs or logs. Report
vulnerabilities through [SECURITY.md](SECURITY.md), not a public issue.
