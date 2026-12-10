# waft

Change-aware structural code search and cross-package drift detector for TypeScript and JavaScript, built with Rust and [oxc](https://oxc.rs).

Inspired by [Aroma: Code Recommendation via Structural Code Search](https://arxiv.org/abs/1812.01158) (Luan et al., OOPSLA 2019).

A code review shows you the diff. It doesn't show you the copy of the function you just fixed that lives in another package and still has the bug. waft finds those copies. It parses every function in the repository, compares their syntax trees, and points at the functions that look like the code you changed. It needs no daemon, index, embeddings, or LLM, and on a large monorepo it finishes in well under a second.

## What it finds

Every example below is real output from running waft against Remy's TypeScript monorepo (about 8,000 files, 40,000 functions, and 265 packages). Each run took 0.2 to 0.5 seconds, except `sweep`.

### A fix that missed a copy

A pull request taught `isRetryableError` in `@remy/chef-service` to retry structured AI provider errors:

```diff
 export function isRetryableError(error: unknown): boolean {
-  if (!(error instanceof Error)) {
-    return false;
-  }
+  if (isRetryableAiProviderError(error)) return true;
+  if (!(error instanceof Error)) return false;
```

Ask waft what else looks like the function before the fix:

```console
$ waft siblings --commit dd3972cf30 --min-score 0.65
indexed 40754 units across 8041 files (265 pkgs) in 81ms parse + 138ms index
Query: isRetryableError (apps/chef-service/src/utils/retry.ts:26-63)
  1. isRetryableError internal/eval-harness/src/retry.ts:29–62  [@remy/eval-harness]  match 100% [fix delta not seen 0%]
     jaccard 100% · 63 leaves · matched lines: L29-31, L33, L35-42, L44, L47-53, L55, L58-60
```

`@remy/eval-harness` has a copy that matches the pre-fix function exactly. `fix delta not seen 0%` means none of the syntax that the fix added appears in that copy. The copy wasn't in the diff, so no reviewer saw it.

### Copies that drifted apart

`waft drift` groups near-identical functions across packages and marks the lines where each copy differs from the others (`!`):

```console
$ waft drift --show-code
DRIFTED CLUSTER #3  [@remy/chef-service, @remy/dom-capture, @remy/pantry-engine]  avg-sim 76%  shared-core 73%  (3 copies across 3 pkgs)
  - hslToRgb packages/dom-capture/src/capture/helpers/color-normalize.ts:172–206 [@remy/dom-capture]  (seed · 88 leaves · divergent lines: L173, L202-204)
       172   function hslToRgb(h: number, s: number, l: number): { r: number; g: number; b: number } {
       173 !   h = ((h % 360) + 360) % 360;
       174     const c = (1 - Math.abs(2 * l - 1)) * s;
  ...
  - hslToRgb packages/pantry-engine/src/utils/parse-gradient-colors.ts:72–84 [@remy/pantry-engine]  (sim 85% · 83 leaves · divergent lines: L83)
        72   function hslToRgb(h: number, s: number, l: number): { r: number; g: number; b: number } {
        73     const c = (1 - Math.abs(2 * l - 1)) * s;
        74     const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  ...
  - hslToRgb apps/chef-service/src/asset-rehost/svg.ts:346–375 [@remy/chef-service]  (sim 67% · 89 leaves · divergent lines: L347, L373-374)
       346   function hslToRgb(h: number, s: number, l: number): [number, number, number] {
       347 !   const hh = ((h % 360) + 360) % 360; // normalize to [0, 360)
       348     const c = (1 - Math.abs(2 * l - 1)) * s;
```

Two copies wrap the hue into `[0, 360)`. The `@remy/pantry-engine` copy doesn't, so it returns the wrong color for a CSS value like `hsl(-30 …)`. The same run found drifted copies of `withRetry`, `oklabToRgb`, `uuidV5`, `parseIniSections`, and an access-control check shared by two packages.

### One helper under many names

Point waft at a line range to find every structural variant of it, even when the copies use different names:

```console
$ waft siblings --span apps/web-client/src/utils/mapWithConcurrency.ts:1-21 --cross-package --min-score 0.5
Query: span apps/web-client/src/utils/mapWithConcurrency.ts:1-21 (apps/web-client/src/utils/mapWithConcurrency.ts:1-21)
  1. runWithConcurrency packages/infra-appsync-api/src/evaluate-code-check.ts:179–201  [@remy/infra-appsync-api]  match 85%
  2. concurrent scripts/src/replay-deploy-selection.ts:107–123  [@remy/scripts]  match 72%
  3. mapLimit internal/user-feedback-pipeline/src/refresh.ts:172–188  [@remy/user-feedback-pipeline]  match 72%
  4. mapWithConcurrency packages/recipe-artifacts/src/export/zip.ts:370–388  [@remy/recipe-artifacts]  match 72%
  ...
  7. pMap apps/kitchen-service/lambda/shared/concurrency.ts:10–40  [@remy/kitchen-service-lambda-shared]  match 58%
  8. mapWithConcurrency packages/autumn-utils/src/migrate-plan-version.ts:192–219  [@remy/autumn-utils]  match 55%
```

Counting the query, that is seven copies of one concurrency limiter under five names. A text search for `mapWithConcurrency` misses the `runWithConcurrency`, `concurrent`, `mapLimit`, and `pMap` copies. Use `--span` the same way before writing a lint rule, to see every variant of the pattern you want to ban.

### Old fixes that never reached a sibling

`waft sweep` builds the index once and replays recent fix commits against `HEAD`:

```console
$ waft sweep --limit 150 --cross-package
sweeping 89 commit(s) against current HEAD...
Swept 89 commit(s) (1921 queried functions) → 2 sibling candidate(s):

1. 105b92e217 2026-11-28 REMY-6101: Allow waiting-customer comment replies & fix positional feedback errors (#9233)
   modified: <anonymous@1081> (apps/web-client/src/components/app/Canvas/comments/positionalFeedbackSync.ts:36-45)
   sibling: executePositionalFeedbackAction apps/chef-service/src/ai/tasks/actions.ts:1646–1662 [@remy/chef-service]  match 88% · jaccard 65% [fix delta not seen 4%]
...
```

Each result names the fix commit, the function it changed, and a function in `HEAD` that still looks like the pre-fix code. These are leads. Read the sibling before deciding whether the fix applies.

## Run it on a pull request

`waft review` runs `siblings` and `drift` on one diff and writes a Markdown report for a reviewer or a review bot:

```console
$ waft review --commit dd3972cf30
```

```markdown
## waft Structural Review (`commit dd3972cf30`)

_Indexed 40754 functions across 8041 files (265 packages) in 242ms. Structural retrieval leads only; inspect cited files to verify whether the change applies._

### 1. Sibling Candidates (Pre-Fix Match, Fix Delta Not Seen)

- **Modified:** `isRetryableError` `apps/chef-service/src/utils/retry.ts:26-63`
  - `isRetryableError` in `internal/eval-harness/src/retry.ts:29-62` (`@remy/eval-harness`) — pre-fix match 100%, jaccard 100% · fix delta not seen (0%) (matched lines: L29-31, L33, L35-42, L44, L47-53, L55, L58-60)

### 2. Cross-Package Duplicated / Drifted Helpers Touched by This PR

- **Drifted copy** (avg-sim 91%, shared-core 95%, packages: @remy/chef-service, @remy/eval-harness)
  - `isRetryableError` in `apps/chef-service/src/utils/retry.ts:28-64` (`@remy/chef-service`) — divergent: L29
  - `isRetryableError` in `internal/eval-harness/src/retry.ts:29-62` (`@remy/eval-harness`) — no divergent lines
```

In CI, pass the PR range and hand the file to your review agent:

```sh
waft review --diff "$BASE_SHA..$HEAD_SHA" --out /tmp/waft-pr-report.md
```

Add `--json` for machine-readable output.

## How it works

1. oxc parses every TypeScript and JavaScript file in parallel and extracts each function, method, and callback.
2. Each function becomes a simplified parse tree. Local variables become `#VAR`, so renaming a variable doesn't change the match. API names and literals stay.
3. Each tree is broken into small structural features. Rare features carry more weight than common ones (IDF).
4. A query retrieves candidates by feature overlap. Aroma's greedy prune step then maps the overlap back to the exact matched lines.
5. For a diff or commit, waft also computes the features the change added, `F(after) \ F(before)`. Each sibling is labeled `not_seen`, `partial`, or `seen` depending on how many of those features it contains.

## Commands

- **`waft review`** runs `siblings` and cross-package `drift` on one diff and writes a Markdown or JSON report for CI and code-review agents.
- **`waft siblings`** finds structurally similar functions for a git diff, a commit SHA, or a line span (`--span file:start-end`).
- **`waft drift`** finds duplicated or drifted functions across packages, repo-wide or scoped to a diff, and marks the divergent lines in each copy.
- **`waft sweep`** replays recent fix commits (`--since`, `--limit`, `--grep`, or `--all-commits`) against `HEAD` and reports siblings that still match the pre-fix code.

Run `waft <command> --help` for flags and more examples.

## Build and install

```sh
cargo build --release
# or install onto PATH:
cargo install --path .
```

## License

[MIT](LICENSE) © Remy, Inc.
