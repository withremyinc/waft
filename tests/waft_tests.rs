use std::fs;
use std::path::{Path, PathBuf};

use waft::extract::{ExtractOptions, extract_snippet_query, extract_span_query};
use waft::git::parse_unified_diff;
use waft::index::{CorpusIndex, DriftOptions, ExcludeSpan, SiblingQuery, diff_sorted};
use waft::walk::{WalkOptions, discover_files};

fn make_temp_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("waft_test_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

#[test]
fn siblings_matches_alpha_renamed_and_type_annotated_ts() {
    let repo = make_temp_repo("alpha_rename");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/fetch.ts",
        r#"
export async function fetchJsonA(endpoint: string, retries: number): Promise<unknown> {
  for (let attempt = 1; attempt <= retries; attempt += 1) {
    try {
      const response = await fetch(endpoint);
      if (!response.ok) {
        throw new Error(`HTTP ${response.status}`);
      }
      return (await response.json()) as Record<string, unknown>;
    } catch (err) {
      if (attempt >= retries) {
        throw err;
      }
      await sleep(attempt * 100);
    }
  }
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/client.ts",
        r#"
export async function loadPayloadB(url: string, maxTries: number) {
  for (let i = 1; i <= maxTries; i += 1) {
    try {
      const res = await fetch(url);
      if (!res.ok) {
        throw new Error(`status ${res.status}`);
      }
      return await res.json();
    } catch (error) {
      if (i >= maxTries) {
        throw error;
      }
      await sleep(i * 100);
    }
  }
}

export function unrelatedMath(x: number, y: number) {
  const sum = x + y;
  const prod = x * y;
  if (sum > prod) {
    return Math.max(sum, prod) - Math.min(x, y);
  }
  return Math.round(prod / (sum + 1));
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());

    let src_a = fs::read_to_string(repo.join("packages/a/src/fetch.ts")).unwrap();
    let q = extract_span_query(&src_a, &repo.join("packages/a/src/fetch.ts"), 2, 17).unwrap();

    let hits = index.find_siblings(&SiblingQuery {
        features: &q.features,
        feature_counts: Some(&q.feature_counts),
        added_fix_features: None,
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/fetch.ts".to_string(),
            line_start: 2,
            line_end: 17,
            shifted_self_name: None,
        }],
        top: 5,
        min_score: 0.65,
        cross_package_only: None,
    });

    assert_eq!(hits.len(), 1, "expected only loadPayloadB to match: {hits:?}");
    assert_eq!(hits[0].name, "loadPayloadB");
    assert!(hits[0].containment >= 0.85, "got containment {}", hits[0].containment);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn diff_aware_fix_detection_distinguishes_not_seen_vs_seen() {
    let repo = make_temp_repo("fix_detect");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/unfixed.ts",
        r#"
export async function runLoopUnfixed(work: () => Promise<string>, limit: number) {
  for (let n = 1; n <= limit; n += 1) {
    try {
      return await work();
    } catch (e) {
      if (n >= limit) {
        logger.error({ err: e, attempt: n }, "giving up");
        throw e;
      }
      await delay(n * 250);
    }
  }
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/fixed.ts",
        r#"
export async function runLoopFixed(work: () => Promise<string>, limit: number, opts: { abortSignal?: AbortSignal }) {
  for (let n = 1; n <= limit; n += 1) {
    try {
      opts.abortSignal?.throwIfAborted();
      return await work();
    } catch (e) {
      if (n >= limit) {
        logger.error({ err: e, attempt: n }, "giving up");
        throw e;
      }
      await delay(n * 250);
    }
  }
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());

    let before = extract_snippet_query(
        r#"
export async function retryQuery(fn: () => Promise<string>, max: number, options: { abortSignal?: AbortSignal }) {
  for (let attempt = 1; attempt <= max; attempt += 1) {
    try {
      return await fn();
    } catch (err) {
      if (attempt >= max) {
        logger.error({ err, attempt }, "giving up");
        throw err;
      }
      await delay(attempt * 250);
    }
  }
}
"#,
    )
    .unwrap();

    let after = extract_snippet_query(
        r#"
export async function retryQuery(fn: () => Promise<string>, max: number, options: { abortSignal?: AbortSignal }) {
  for (let attempt = 1; attempt <= max; attempt += 1) {
    try {
      options.abortSignal?.throwIfAborted();
      return await fn();
    } catch (err) {
      if (attempt >= max) {
        logger.error({ err, attempt }, "giving up");
        throw err;
      }
      await delay(attempt * 250);
    }
  }
}
"#,
    )
    .unwrap();

    let added_fix = diff_sorted(&after.features, &before.features);
    assert!(!added_fix.is_empty());

    let hits = index.find_siblings(&SiblingQuery {
        features: &before.features,
        feature_counts: Some(&before.feature_counts),
        added_fix_features: Some(&added_fix),
        excludes: Vec::new(),
        top: 5,
        min_score: 0.60,
        cross_package_only: None,
    });

    assert_eq!(hits.len(), 2, "expected both copies: {hits:?}");
    assert_eq!(hits[0].name, "runLoopUnfixed");
    assert_eq!(hits[0].fix_status.as_deref(), Some("not_seen"));
    assert_eq!(hits[1].name, "runLoopFixed");
    assert_eq!(hits[1].fix_status.as_deref(), Some("seen"));

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn siblings_tolerates_interleaved_logging_and_reordered_guards() {
    let repo = make_temp_repo("interleaved_reorder");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/validate.ts",
        r#"
export function checkPathA(input: unknown): boolean {
  if (typeof input !== "string" || input.length === 0) return false;
  if (!input.startsWith("/") || input.startsWith("//")) return false;
  if (input.includes("://") || input.includes("\\")) return false;
  try {
    return new URL(input, RETURN_BASE).origin === RETURN_BASE;
  } catch {
    return false;
  }
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/validate.ts",
        r#"
export function checkPathB(candidate: unknown): boolean {
  if (typeof candidate !== "string" || candidate.length === 0) return false;
  logger.debug({ candidate }, "validating return path");
  if (candidate.includes("://") || candidate.includes("\\")) return false;
  if (!candidate.startsWith("/") || candidate.startsWith("//")) return false;
  try {
    const parsed = new URL(candidate, RETURN_BASE);
    return parsed.origin === RETURN_BASE;
  } catch {
    return false;
  }
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());
    let src_a = fs::read_to_string(repo.join("packages/a/src/validate.ts")).unwrap();
    let q = extract_span_query(&src_a, &repo.join("packages/a/src/validate.ts"), 2, 11).unwrap();

    let hits = index.find_siblings(&SiblingQuery {
        features: &q.features,
        feature_counts: Some(&q.feature_counts),
        added_fix_features: None,
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/validate.ts".to_string(),
            line_start: 2,
            line_end: 11,
            shifted_self_name: None,
        }],
        top: 5,
        min_score: 0.70,
        cross_package_only: None,
    });

    assert_eq!(hits.len(), 1, "expected checkPathB despite logging + reordered guards: {hits:?}");
    assert_eq!(hits[0].name, "checkPathB");
    assert!(hits[0].containment >= 0.75, "got containment {}", hits[0].containment);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn span_query_preserves_outer_closure_local_var_scoping() {
    let repo = make_temp_repo("outer_closure_scope");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/handler.ts",
        r#"
export async function handleOrder(orderId: string, client: StorageClient) {
  const key = buildOrderKey(orderId);
  const run = async () => {
    const item = await client.getItem({ Key: key });
    if (!item || !item.status) {
      throw new Error("missing order");
    }
    return normalizeStatus(item.status);
  };
  return run();
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/worker.ts",
        r#"
export async function loadRecord(recordId: string, store: StorageClient) {
  const lookupKey = buildOrderKey(recordId);
  const row = await store.getItem({ Key: lookupKey });
  if (!row || !row.status) {
    throw new Error("missing order");
  }
  return normalizeStatus(row.status);
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());

    // Span covers only lines 5-9 inside the inner closure; `client` and `key` are declared above!
    let src_a = fs::read_to_string(repo.join("packages/a/src/handler.ts")).unwrap();
    let q = extract_span_query(&src_a, &repo.join("packages/a/src/handler.ts"), 5, 9).unwrap();

    let hits = index.find_siblings(&SiblingQuery {
        features: &q.features,
        feature_counts: Some(&q.feature_counts),
        added_fix_features: None,
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/handler.ts".to_string(),
            line_start: 1,
            line_end: 12,
            shifted_self_name: None,
        }],
        top: 5,
        min_score: 0.75,
        cross_package_only: None,
    });

    assert_eq!(hits.len(), 1, "expected loadRecord to match inner closure span: {hits:?}");
    assert_eq!(hits[0].name, "loadRecord");
    assert!(hits[0].containment >= 0.85, "got containment {}", hits[0].containment);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn shifted_self_match_is_suppressed_when_fix_delta_already_seen() {
    let repo = make_temp_repo("shifted_self");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);

    write_file(
        &repo,
        "packages/a/src/retry.ts",
        r#"
// Pretend 20 lines were inserted above this function in a later commit.
export function helper1() { return 1; }
export function helper2() { return 2; }
export function helper3() { return 3; }

export function isRetryable(err: unknown): boolean {
  if (isProviderStreamError(err)) return true;
  if (!(err instanceof Error)) return false;
  const msg = err.message.toLowerCase();
  return msg.includes("429") || msg.includes("timeout") || msg.includes("econnreset");
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());

    let before = extract_snippet_query(
        r#"
export function isRetryable(err: unknown): boolean {
  if (!(err instanceof Error)) return false;
  const msg = err.message.toLowerCase();
  return msg.includes("429") || msg.includes("timeout") || msg.includes("econnreset");
}
"#,
    )
    .unwrap();

    let after = extract_snippet_query(
        r#"
export function isRetryable(err: unknown): boolean {
  if (isProviderStreamError(err)) return true;
  if (!(err instanceof Error)) return false;
  const msg = err.message.toLowerCase();
  return msg.includes("429") || msg.includes("timeout") || msg.includes("econnreset");
}
"#,
    )
    .unwrap();

    let added_fix = diff_sorted(&after.features, &before.features);
    // Exclude lines 1-5 (old pre-shift lines), with shifted_self_name = Some("isRetryable").
    let hits = index.find_siblings(&SiblingQuery {
        features: &before.features,
        feature_counts: Some(&before.feature_counts),
        added_fix_features: Some(&added_fix),
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/retry.ts".to_string(),
            line_start: 1,
            line_end: 5,
            shifted_self_name: Some("isRetryable".to_string()),
        }],
        top: 5,
        min_score: 0.60,
        cross_package_only: None,
    });

    assert!(hits.is_empty(), "shifted self-match should be suppressed: {hits:?}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn cross_package_filter_excludes_same_package_hits() {
    let repo = make_temp_repo("cross_pkg_filter");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    let body = r#"
export function parseGithubRepo(raw: string | null): string | null {
  if (!raw) return null;
  try {
    const parsed = new URL(raw);
    if (parsed.hostname.toLowerCase() !== "github.com") return null;
    const parts = parsed.pathname.replace(/^\/+|\/+$/g, "").replace(/\.git$/i, "").split("/");
    if (parts.length !== 2 || parts.some((p) => p.length === 0)) return null;
    return parts.join("/").toLowerCase();
  } catch {
    return null;
  }
}
"#;

    write_file(&repo, "packages/a/src/one.ts", body);
    write_file(&repo, "packages/a/src/two.ts", body);
    write_file(&repo, "packages/b/src/three.ts", body);

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());
    let src = fs::read_to_string(repo.join("packages/a/src/one.ts")).unwrap();
    let q = extract_span_query(&src, &repo.join("packages/a/src/one.ts"), 2, 13).unwrap();

    let hits = index.find_siblings(&SiblingQuery {
        features: &q.features,
        feature_counts: Some(&q.feature_counts),
        added_fix_features: None,
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/one.ts".to_string(),
            line_start: 2,
            line_end: 13,
            shifted_self_name: None,
        }],
        top: 5,
        min_score: 0.70,
        cross_package_only: Some("@test/a".to_string()),
    });

    assert_eq!(hits.len(), 1, "expected only @test/b hit: {hits:?}");
    assert_eq!(hits[0].package, "@test/b");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn different_apis_with_similar_control_flow_do_not_false_match() {
    let repo = make_temp_repo("different_apis");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/s3.ts",
        r#"
export async function fetchFromBucket(bucket: string, key: string) {
  try {
    const out = await s3Client.send(new GetObjectCommand({ Bucket: bucket, Key: key }));
    if (!out.Body) throw new Error("empty s3 object");
    return await out.Body.transformToByteArray();
  } catch (err) {
    logger.error({ err, bucket, key }, "s3_get_failed");
    throw err;
  }
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/stripe.ts",
        r#"
export async function cancelCustomerInvoice(customerId: string, invoiceId: string) {
  try {
    const res = await stripeApi.invoices.voidInvoice(invoiceId, { idempotencyKey: customerId });
    if (!res.status) throw new Error("missing invoice status");
    return normalizeInvoiceState(res.status);
  } catch (err) {
    metrics.increment("invoice_void_failed", { customerId });
    throw err;
  }
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(files, ExtractOptions::default());
    let src = fs::read_to_string(repo.join("packages/a/src/s3.ts")).unwrap();
    let q = extract_span_query(&src, &repo.join("packages/a/src/s3.ts"), 2, 11).unwrap();

    let hits = index.find_siblings(&SiblingQuery {
        features: &q.features,
        feature_counts: Some(&q.feature_counts),
        added_fix_features: None,
        excludes: vec![ExcludeSpan {
            rel_path: "packages/a/src/s3.ts".to_string(),
            line_start: 2,
            line_end: 11,
            shifted_self_name: None,
        }],
        top: 5,
        min_score: 0.65,
        cross_package_only: None,
    });

    assert!(
        hits.is_empty(),
        "unrelated APIs with generic try/catch should stay below 0.65: {hits:?}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn drift_clusters_cross_package_and_pinpoints_divergent_line() {
    let repo = make_temp_repo("drift_pinpoint");
    write_file(&repo, "packages/a/package.json", r#"{"name":"@test/a"}"#);
    write_file(&repo, "packages/b/package.json", r#"{"name":"@test/b"}"#);

    write_file(
        &repo,
        "packages/a/src/norm.ts",
        r#"
export function normalizeHueA(h: number, s: number, l: number) {
  h = ((h % 360) + 360) % 360;
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  const m = l - c / 2;
  let r = 0;
  let g = 0;
  let b = 0;
  if (h < 60) {
    r = c;
    g = x;
  } else if (h < 120) {
    r = x;
    g = c;
  } else {
    g = c;
    b = x;
  }
  return { r: Math.round((r + m) * 255), g: Math.round((g + m) * 255), b: Math.round((b + m) * 255) };
}
"#,
    );

    write_file(
        &repo,
        "packages/b/src/norm.ts",
        r#"
export function normalizeHueB(hue: number, sat: number, lit: number) {
  const c = (1 - Math.abs(2 * lit - 1)) * sat;
  const x = c * (1 - Math.abs(((hue / 60) % 2) - 1));
  const m = lit - c / 2;
  let r = 0;
  let g = 0;
  let b = 0;
  if (hue < 60) {
    r = c;
    g = x;
  } else if (hue < 120) {
    r = x;
    g = c;
  } else {
    g = c;
    b = x;
  }
  return { r: Math.round((r + m) * 255), g: Math.round((g + m) * 255), b: Math.round((b + m) * 255) };
}
"#,
    );

    let files = discover_files(&repo, &WalkOptions::default());
    let index = CorpusIndex::build(
        files,
        ExtractOptions {
            min_leaves: 25,
            ..Default::default()
        },
    );
    let clusters = index.find_drift(&DriftOptions {
        cross_package_only: true,
        min_sim: 0.65,
        max_sim: 0.99,
        min_leaves: 25,
        min_logic_nodes: 3,
        top: 5,
        seed_units: None,
    });

    assert_eq!(clusters.len(), 1, "expected 1 cross-package cluster: {clusters:?}");
    let member_a = clusters[0]
        .members
        .iter()
        .find(|m| m.name == "normalizeHueA")
        .unwrap();
    assert!(
        member_a.divergent_lines.contains(&3),
        "expected line 3 in divergent_lines, got {:?}",
        member_a.divergent_lines
    );
    assert!(
        !member_a.divergent_lines.contains(&11) && !member_a.divergent_lines.contains(&14),
        "repeated shared branch lines should not be flagged divergent: {:?}",
        member_a.divergent_lines
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn unified_diff_parser_handles_multiple_files_and_single_line_hunks() {
    let diff = r#"diff --git a/src/a.ts b/src/a.ts
--- a/src/a.ts
+++ b/src/a.ts
@@ -10 +10,2 @@ function foo() {
@@ -40,3 +41,0 @@ function bar() {
diff --git a/src/deleted.ts b/src/deleted.ts
--- a/src/deleted.ts
+++ /dev/null
@@ -1,5 +0,0 @@
diff --git a/src/b.tsx b/src/b.tsx
--- a/src/b.tsx
+++ b/src/b.tsx
@@ -22,4 +22,6 @@ export const C = () => {
"#;

    let files = parse_unified_diff(diff);
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].rel_path, "src/a.ts");
    assert_eq!(files[0].hunks.len(), 2);
    assert_eq!((files[0].hunks[0].old_start, files[0].hunks[0].old_end), (10, 10));
    assert_eq!((files[0].hunks[0].new_start, files[0].hunks[0].new_end), (10, 11));
    assert_eq!((files[0].hunks[1].old_start, files[0].hunks[1].old_end), (40, 42));
    assert_eq!(files[1].rel_path, "src/b.tsx");
    assert_eq!((files[1].hunks[0].new_start, files[1].hunks[0].new_end), (22, 27));
}
