# waft

Change-aware structural code search and cross-package drift detector for TypeScript and JavaScript, built with Rust and [oxc](https://oxc.rs).

Inspired by [Aroma: Code Recommendation via Structural Code Search](https://arxiv.org/abs/1812.01158) (Luan et al., OOPSLA 2019).

## Commands

- **`waft review`** — Single-pass PR structural review combining sibling candidates + cross-package drift into one Markdown or JSON report (designed for CI & code-review agents).
- **`waft siblings`** — Find structurally similar functions for a git diff, commit SHA, or file line span (`--span file:start-end`). For diffs/commits, scores each sibling against `F(after) \ F(before)` (`not_seen`, `partial`, `seen`).
- **`waft drift`** — Find duplicated or drifted functions across packages (repo-wide or PR-scoped), highlighting divergent lines per copy.
- **`waft sweep`** — Build the index once (~200–300 ms) and sweep recent git history (`--since`, `--limit`, `--grep`, or `--all-commits`) for past fixes with sibling candidates in `HEAD`.

## Build & install

```sh
cargo build --release
# or install onto PATH:
cargo install --path .
```

## Examples

```sh
# Single-pass PR review report (used in CI / Codex Code Review)
waft review --diff origin/main --repo ~/Projects/remy-ts --out /tmp/waft-pr-report.md

# Drill into a specific commit or line span
waft siblings --commit <sha> --repo ~/Projects/remy-ts --show-code
waft siblings --span apps/chef-service/src/utils/retry.ts:90-135 --repo ~/Projects/remy-ts --show-code

# Audit cross-package drifted helpers
waft drift --repo ~/Projects/remy-ts --show-code

# Sweep recent fix commits against current HEAD
waft sweep --since 90d --limit 200 --repo ~/Projects/remy-ts
```

## License

[MIT](LICENSE) © Remy, Inc.
