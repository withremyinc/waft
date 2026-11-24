use std::fs;
use std::path::Path;
use std::process::Command;

use rustc_hash::FxHashMap;

use crate::extract::{ExtractOptions, extract_file_units, extract_span_query};
use crate::index::diff_sorted;
use crate::walk::{is_declaration_file, is_generated_path, is_supported_extension, is_test_path};

#[derive(Debug, Clone)]
pub enum DiffSpec {
    /// Working tree vs `base_rev` (e.g. `HEAD`, `main`, `HEAD~1`).
    WorkingTree { base_rev: String },
    /// Two explicit commits/refs: `before_rev..after_rev` (e.g. `--commit <sha>` -> `<sha>~1..<sha>`).
    CommitRange { before_rev: String, after_rev: String },
}

#[derive(Debug, Clone)]
pub struct DiffHunk {
    pub old_start: u32,
    pub old_end: u32,
    pub new_start: u32,
    pub new_end: u32,
}

#[derive(Debug, Clone)]
pub struct ChangedFileDiff {
    pub rel_path: String,
    pub hunks: Vec<DiffHunk>,
}

/// One query extracted from a modified function/hunk in a diff or commit.
#[derive(Debug, Clone)]
pub struct DiffSiblingQuery {
    pub rel_path: String,
    pub unit_name: String,
    pub before_line_start: u32,
    pub before_line_end: u32,
    pub after_line_start: u32,
    pub after_line_end: u32,
    pub query_leaf_count: u32,
    pub before_features: Vec<u64>,
    pub before_feature_counts: FxHashMap<u64, u32>,
    pub added_fix_features: Vec<u64>,
}

impl DiffSpec {
    pub fn from_diff_arg(rev: &str) -> Self {
        if let Some((a, b)) = rev.split_once("...") {
            return DiffSpec::CommitRange {
                before_rev: a.to_string(),
                after_rev: b.to_string(),
            };
        }
        if let Some((a, b)) = rev.split_once("..") {
            return DiffSpec::CommitRange {
                before_rev: a.to_string(),
                after_rev: b.to_string(),
            };
        }
        DiffSpec::WorkingTree {
            base_rev: rev.to_string(),
        }
    }

    pub fn from_commit(sha: &str) -> Self {
        DiffSpec::CommitRange {
            before_rev: format!("{sha}~1"),
            after_rev: sha.to_string(),
        }
    }

    pub fn before_rev(&self) -> &str {
        match self {
            DiffSpec::WorkingTree { base_rev } => base_rev,
            DiffSpec::CommitRange { before_rev, .. } => before_rev,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommitMeta {
    pub sha: String,
    pub date: String,
    pub subject: String,
}

/// List recent commits touching TS/JS files for `waft sweep`.
pub fn collect_sweep_commits(
    repo_root: &Path,
    since: Option<&str>,
    grep: Option<&str>,
    limit: usize,
) -> Result<Vec<CommitMeta>, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root)
        .arg("log")
        .arg("--no-merges")
        .arg(format!("-n{limit}"))
        .arg("--format=%H%x1f%cs%x1f%s");

    if let Some(s) = since {
        cmd.arg(format!("--since={s}"));
    }
    if let Some(g) = grep {
        cmd.arg("--extended-regexp")
            .arg("--regexp-ignore-case")
            .arg(format!("--grep={g}"));
    }
    cmd.args(["--", "*.ts", "*.tsx", "*.mts", "*.cts", "*.js", "*.jsx"]);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `git log`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`git log` failed (exit {}): {}",
            out.status.code().unwrap_or(1),
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut commits = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.splitn(3, '\x1f');
        if let (Some(sha), Some(date), Some(subject)) = (parts.next(), parts.next(), parts.next())
            && !sha.is_empty()
        {
            commits.push(CommitMeta {
                sha: sha.to_string(),
                date: date.to_string(),
                subject: subject.to_string(),
            });
        }
    }
    Ok(commits)
}

pub fn collect_changed_files(
    repo_root: &Path,
    spec: &DiffSpec,
    include_tests: bool,
) -> Result<Vec<ChangedFileDiff>, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root)
        .arg("diff")
        .arg("--unified=0")
        .arg("--no-color")
        .arg("--no-ext-diff");

    match spec {
        DiffSpec::WorkingTree { base_rev } => {
            cmd.arg(base_rev);
        }
        DiffSpec::CommitRange {
            before_rev,
            after_rev,
        } => {
            cmd.arg(before_rev).arg(after_rev);
        }
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `git diff`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`git diff` failed (exit {}): {}",
            out.status.code().unwrap_or(1),
            stderr.trim()
        ));
    }

    let diff_text = String::from_utf8_lossy(&out.stdout);
    let parsed = parse_unified_diff(&diff_text);

    Ok(parsed
        .into_iter()
        .filter(|cf| {
            let p = Path::new(&cf.rel_path);
            if !is_supported_extension(p) || is_declaration_file(p) {
                return false;
            }
            if is_generated_path(&cf.rel_path) {
                return false;
            }
            if !include_tests && is_test_path(&cf.rel_path) {
                return false;
            }
            !cf.hunks.is_empty()
        })
        .collect())
}

pub fn git_show_file(repo_root: &Path, rev: &str, rel_path: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(repo_root)
        .arg("show")
        .arg(format!("{rev}:{rel_path}"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

pub fn read_after_file(repo_root: &Path, spec: &DiffSpec, rel_path: &str) -> Option<String> {
    match spec {
        DiffSpec::WorkingTree { .. } => fs::read_to_string(repo_root.join(rel_path)).ok(),
        DiffSpec::CommitRange { after_rev, .. } => git_show_file(repo_root, after_rev, rel_path),
    }
}

/// Build per-function sibling queries from a git diff/commit.
///
/// For each modified function in the before revision:
/// - If compact (<= 90 leaves), queries the entire pre-fix function body.
/// - If large (> 90 leaves), queries the pre-fix modified hunk expanded by ±6 lines
///   (still using full-file semantic scoping so local variables become `#VAR`).
///
/// Also computes `added_fix_features = F(after) \ F(before)` so siblings can be flagged as
/// missing, partial, or already containing the fix.
pub fn extract_diff_sibling_queries(
    repo_root: &Path,
    spec: &DiffSpec,
    changed: &[ChangedFileDiff],
) -> Vec<DiffSiblingQuery> {
    let mut queries = Vec::new();
    let before_rev = spec.before_rev();

    for cf in changed {
        let Some(before_src) = git_show_file(repo_root, before_rev, &cf.rel_path) else {
            continue; // newly added file has no pre-fix code
        };
        let Some(after_src) = read_after_file(repo_root, spec, &cf.rel_path) else {
            continue; // deleted file
        };

        let path = Path::new(&cf.rel_path);
        let before_units = extract_file_units(
            &before_src,
            path,
            ExtractOptions {
                min_leaves: 10,
                retain_leaves: true,
            },
        );
        let after_units = extract_file_units(
            &after_src,
            path,
            ExtractOptions {
                min_leaves: 6,
                retain_leaves: false,
            },
        );

        let mut seen_before_units: Vec<(u32, u32)> = Vec::new();

        for hunk in &cf.hunks {
            // Find the tightest enclosing unit in `before_src` overlapping this hunk.
            let old_unit = before_units
                .iter()
                .filter(|u| u.line_start <= hunk.old_end && u.line_end >= hunk.old_start)
                .min_by_key(|u| u.line_end.saturating_sub(u.line_start));

            let new_unit = after_units
                .iter()
                .filter(|u| u.line_start <= hunk.new_end && u.line_end >= hunk.new_start)
                .min_by_key(|u| u.line_end.saturating_sub(u.line_start));

            match old_unit {
                Some(bu) => {
                    // For compact units, deduplicate per unit; for large units, allow per-hunk windows.
                    if bu.leaf_count <= 90 {
                        if seen_before_units
                            .iter()
                            .any(|&(s, e)| s == bu.line_start && e == bu.line_end)
                        {
                            continue;
                        }
                        seen_before_units.push((bu.line_start, bu.line_end));

                        let (after_feats, after_ls, after_le) = match new_unit {
                            Some(au) => (au.features.clone(), au.line_start, au.line_end),
                            None => (Vec::new(), hunk.new_start, hunk.new_end),
                        };
                        let added_fix = diff_sorted(&after_feats, &bu.features);

                        queries.push(DiffSiblingQuery {
                            rel_path: cf.rel_path.clone(),
                            unit_name: bu.name.clone(),
                            before_line_start: bu.line_start,
                            before_line_end: bu.line_end,
                            after_line_start: after_ls,
                            after_line_end: after_le,
                            query_leaf_count: bu.leaf_count,
                            before_features: bu.features.clone(),
                            before_feature_counts: bu.feature_counts.clone().unwrap_or_default(),
                            added_fix_features: added_fix,
                        });
                    } else {
                        // Large function: focus on the modified hunk ±6 lines within the unit bounds.
                        let b_start = hunk.old_start.saturating_sub(6).max(bu.line_start);
                        let b_end = (hunk.old_end + 6).min(bu.line_end);
                        let a_start = hunk.new_start.saturating_sub(6);
                        let a_end = hunk.new_end + 6;

                        let Some(bq) = extract_span_query(&before_src, path, b_start, b_end)
                        else {
                            continue;
                        };
                        if bq.leaf_count < 10 {
                            continue;
                        }
                        let after_feats = extract_span_query(&after_src, path, a_start, a_end)
                            .map(|aq| aq.features)
                            .unwrap_or_default();
                        let added_fix = diff_sorted(&after_feats, &bq.features);

                        queries.push(DiffSiblingQuery {
                            rel_path: cf.rel_path.clone(),
                            unit_name: format!("{} (hunk L{}-L{})", bu.name, b_start, b_end),
                            before_line_start: b_start,
                            before_line_end: b_end,
                            after_line_start: a_start,
                            after_line_end: a_end,
                            query_leaf_count: bq.leaf_count,
                            before_features: bq.features,
                            before_feature_counts: bq.feature_counts,
                            added_fix_features: added_fix,
                        });
                    }
                }
                None => {
                    // Hunk outside any function (e.g. top-level code); query expanded window if substantial.
                    let b_start = hunk.old_start.saturating_sub(4).max(1);
                    let b_end = hunk.old_end + 4;
                    let Some(bq) = extract_span_query(&before_src, path, b_start, b_end)
                    else {
                        continue;
                    };
                    if bq.leaf_count < 12 {
                        continue;
                    }
                    let a_start = hunk.new_start.saturating_sub(4).max(1);
                    let a_end = hunk.new_end + 4;
                    let after_feats = extract_span_query(&after_src, path, a_start, a_end)
                        .map(|aq| aq.features)
                        .unwrap_or_default();
                    let added_fix = diff_sorted(&after_feats, &bq.features);

                    queries.push(DiffSiblingQuery {
                        rel_path: cf.rel_path.clone(),
                        unit_name: format!("<top-level L{}-L{}>", b_start, b_end),
                        before_line_start: b_start,
                        before_line_end: b_end,
                        after_line_start: a_start,
                        after_line_end: a_end,
                        query_leaf_count: bq.leaf_count,
                        before_features: bq.features,
                        before_feature_counts: bq.feature_counts,
                        added_fix_features: added_fix,
                    });
                }
            }
        }
    }

    queries
}

pub fn parse_unified_diff(diff: &str) -> Vec<ChangedFileDiff> {
    let mut files: Vec<ChangedFileDiff> = Vec::new();
    let mut current_path: Option<String> = None;
    let mut current_hunks: Vec<DiffHunk> = Vec::new();

    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(prev_path) = current_path.take()
                && !current_hunks.is_empty()
            {
                files.push(ChangedFileDiff {
                    rel_path: prev_path,
                    hunks: std::mem::take(&mut current_hunks),
                });
            }
            if rest == "/dev/null" {
                current_path = None;
            } else {
                let cleaned = rest.strip_prefix("b/").unwrap_or(rest).trim();
                current_path = Some(cleaned.to_string());
            }
        } else if line.starts_with("@@ ")
            && current_path.is_some()
            && let Some(hunk) = parse_hunk_header(line)
        {
            current_hunks.push(hunk);
        }
    }

    if let Some(prev_path) = current_path
        && !current_hunks.is_empty()
    {
        files.push(ChangedFileDiff {
            rel_path: prev_path,
            hunks: current_hunks,
        });
    }

    files
}

fn parse_hunk_header(line: &str) -> Option<DiffHunk> {
    // Format: @@ -old_start[,old_count] +new_start[,new_count] @@ ...
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let ranges = &rest[..end];
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;

    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;

    let old_s = old_start.max(1);
    let old_e = if old_count == 0 {
        old_s
    } else {
        old_start + old_count - 1
    };
    let new_s = new_start.max(1);
    let new_e = if new_count == 0 {
        new_s
    } else {
        new_start + new_count - 1
    };

    Some(DiffHunk {
        old_start: old_s,
        old_end: old_e,
        new_start: new_s,
        new_end: new_e,
    })
}

fn parse_range_pair(s: &str) -> Option<(u32, u32)> {
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}
