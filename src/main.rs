use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use waft::extract::{ExtractOptions, extract_span_query};
use waft::git::{
    DiffSiblingQuery, DiffSpec, collect_changed_files, collect_sweep_commits,
    extract_diff_sibling_queries,
};
use waft::index::{CorpusIndex, DriftOptions, ExcludeSpan, SiblingHit, SiblingQuery};
use waft::output::{
    DriftReport, ReviewReport, SiblingQuerySection, SiblingsReport, SweepFinding, SweepReport,
    print_drift_human, print_siblings_human, print_sweep_human, render_review_markdown,
};
use waft::walk::{WalkOptions, detect_package, discover_files};

const DEFAULT_MAX_LINES: usize = 24;

#[derive(Parser, Debug)]
#[command(
    name = "waft",
    version,
    about = "Change-aware structural code search and cross-package drift detector for TypeScript/JavaScript",
    long_about = "waft indexes TypeScript and JavaScript functions with oxc and Aroma-style AST features\nto find sibling candidates of a change, detect cross-package helper drift, and sweep git history."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Generate a single-pass PR structural review report (sibling candidates + cross-package drift)
    #[command(after_help = "Examples:
  waft review --diff origin/main
  waft review --diff main..HEAD --out /tmp/waft-pr-report.md
  waft review --commit abc1234 --json")]
    Review(ReviewArgs),

    /// Find structurally similar siblings for a git diff, commit, or file line span
    #[command(after_help = "Examples:
  waft siblings --diff origin/main --show-code
  waft siblings --commit abc1234
  waft siblings --span apps/chef-service/src/utils/retry.ts:90-135 --show-code")]
    Siblings(SiblingsArgs),

    /// Find duplicated or drifted functions across packages (repo-wide or PR-scoped)
    #[command(after_help = "Examples:
  waft drift --show-code
  waft drift --diff origin/main
  waft drift --min-sim 0.72 --max-sim 0.95 --top 10")]
    Drift(DriftArgs),

    /// Sweep recent git history (single index pass) for past fixes with sibling candidates in HEAD
    #[command(after_help = "Examples:
  waft sweep --since 14d
  waft sweep --limit 100 --cross-package
  waft sweep --all-commits --since 30d --json")]
    Sweep(SweepArgs),
}

#[derive(Args, Debug)]
struct CommonRepoArgs {
    /// Path to the repository root
    #[arg(long, default_value = ".")]
    repo: PathBuf,

    /// Include test files (__test__, *.test.*, *.spec.*)
    #[arg(long)]
    include_tests: bool,

    /// Output machine-readable JSON on stdout
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct ReviewArgs {
    #[command(flatten)]
    common: CommonRepoArgs,

    /// Git diff spec (e.g. `origin/main`, `main..HEAD`, `HEAD`)
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD")]
    diff: Option<String>,

    /// Review a specific commit SHA (`<sha>~1..<sha>`)
    #[arg(long, conflicts_with = "diff")]
    commit: Option<String>,

    /// Write the report to a file in addition to stdout
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct SiblingsArgs {
    #[command(flatten)]
    common: CommonRepoArgs,

    /// Query modified functions from a git diff (e.g. `origin/main`, `HEAD`, `main..HEAD`)
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD")]
    diff: Option<String>,

    /// Query modified functions from a specific commit SHA (`<sha>~1..<sha>`)
    #[arg(long, conflicts_with = "diff")]
    commit: Option<String>,

    /// Query a 1-based line range: `path/to/file.ts:start-end`
    #[arg(long, conflicts_with_all = ["diff", "commit"])]
    span: Option<String>,

    /// Maximum sibling hits per query
    #[arg(long, default_value_t = 8)]
    top: usize,

    /// Minimum Aroma Phase II containment score (0.0..=1.0)
    #[arg(long, default_value_t = 0.55)]
    min_score: f64,

    /// Only show siblings in a different package from the queried file
    #[arg(long)]
    cross_package: bool,

    /// Print annotated source excerpts marking matched (=) and extra (~) lines
    #[arg(long)]
    show_code: bool,
}

#[derive(Args, Debug)]
struct DriftArgs {
    #[command(flatten)]
    common: CommonRepoArgs,

    /// Scope drift check to functions touched in a git diff (e.g. `origin/main`, `HEAD`)
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD")]
    diff: Option<String>,

    /// Scope drift check to functions touched in a specific commit SHA
    #[arg(long, conflicts_with = "diff")]
    commit: Option<String>,

    /// Include intra-package duplicates (default: cross-package only)
    #[arg(long)]
    same_package: bool,

    /// Minimum IDF-weighted Jaccard similarity (0.0..=1.0)
    #[arg(long, default_value_t = 0.65)]
    min_sim: f64,

    /// Maximum similarity (< 1.0 focuses on drifted copies; 1.0 includes exact clones)
    #[arg(long, default_value_t = 0.99)]
    max_sim: f64,

    /// Maximum clusters to report
    #[arg(long, default_value_t = 20)]
    top: usize,

    /// Print annotated source excerpts marking divergent (!) lines per copy
    #[arg(long)]
    show_code: bool,
}

#[derive(Args, Debug)]
struct SweepArgs {
    #[command(flatten)]
    common: CommonRepoArgs,

    /// Git `--since` window (e.g. `14d`, `90d`, `2026-01-01`)
    #[arg(long)]
    since: Option<String>,

    /// Maximum matching commits to sweep
    #[arg(long, default_value_t = 50)]
    limit: usize,

    /// Regex passed to `git log --grep` (default: `^fix` unless `--all-commits` is set)
    #[arg(long)]
    grep: Option<String>,

    /// Sweep all commits touching TS/JS files, not just `^fix` commits
    #[arg(long, conflicts_with = "grep")]
    all_commits: bool,

    /// Minimum containment score (0.0..=1.0)
    #[arg(long, default_value_t = 0.68)]
    min_score: f64,

    /// Only report siblings in a different package from the modified file
    #[arg(long)]
    cross_package: bool,

    /// Maximum total candidates to output
    #[arg(long, default_value_t = 40)]
    max_findings: usize,

    /// Print annotated source excerpts for each candidate
    #[arg(long)]
    show_code: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Commands::Review(args) => run_review(args),
        Commands::Siblings(args) => run_siblings(args),
        Commands::Drift(args) => run_drift(args),
        Commands::Sweep(args) => run_sweep(args),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn build_index(common: &CommonRepoArgs, min_leaves: u32) -> Result<(PathBuf, CorpusIndex), String> {
    let repo_root = fs::canonicalize(&common.repo).map_err(|e| {
        format!(
            "cannot access repo `{}`: {e}. Pass --repo <path> pointing to a valid directory.",
            common.repo.display()
        )
    })?;
    let files = discover_files(
        &repo_root,
        &WalkOptions {
            include_tests: common.include_tests,
        },
    );
    let index = CorpusIndex::build(
        files,
        ExtractOptions {
            min_leaves,
            retain_leaves: false,
        },
    );
    if !common.json {
        eprintln!(
            "indexed {} units across {} files ({} pkgs) in {}ms parse + {}ms index",
            index.stats.units_indexed,
            index.stats.files_discovered,
            index.stats.packages,
            index.stats.parse_ms,
            index.stats.index_ms
        );
    }
    Ok((repo_root, index))
}

fn resolve_diff_spec(diff: Option<&str>, commit: Option<&str>) -> (DiffSpec, String) {
    if let Some(sha) = commit {
        (DiffSpec::from_commit(sha), format!("commit {sha}"))
    } else if let Some(rev) = diff {
        (DiffSpec::from_diff_arg(rev), rev.to_string())
    } else {
        (
            DiffSpec::WorkingTree {
                base_rev: "HEAD".to_string(),
            },
            "HEAD".to_string(),
        )
    }
}

fn query_diff_siblings(
    repo_root: &Path,
    index: &CorpusIndex,
    dq: &DiffSiblingQuery,
    top: usize,
    min_score: f64,
    cross_package: bool,
    pkg_cache: &mut FxHashMap<PathBuf, String>,
) -> Vec<SiblingHit> {
    let cross_pkg = if cross_package {
        Some(detect_package(repo_root, &repo_root.join(&dq.rel_path), pkg_cache))
    } else {
        None
    };
    let added = if dq.added_fix_features.is_empty() {
        None
    } else {
        Some(dq.added_fix_features.as_slice())
    };
    let self_name = if !dq.unit_name.starts_with('<') && !dq.unit_name.contains(" (hunk ") {
        Some(dq.unit_name.clone())
    } else {
        None
    };

    index.find_siblings(&SiblingQuery {
        features: &dq.before_features,
        feature_counts: Some(&dq.before_feature_counts),
        added_fix_features: added,
        excludes: vec![
            ExcludeSpan {
                rel_path: dq.rel_path.clone(),
                line_start: dq.before_line_start,
                line_end: dq.before_line_end,
                shifted_self_name: self_name.clone(),
            },
            ExcludeSpan {
                rel_path: dq.rel_path.clone(),
                line_start: dq.after_line_start,
                line_end: dq.after_line_end,
                shifted_self_name: self_name,
            },
        ],
        top,
        min_score,
        cross_package_only: cross_pkg,
    })
}

fn run_review(args: ReviewArgs) -> Result<(), String> {
    let (repo_root, index) = build_index(&args.common, 10)?;
    let (spec, diff_label) = resolve_diff_spec(args.diff.as_deref(), args.commit.as_deref());
    let changed = collect_changed_files(&repo_root, &spec, args.common.include_tests)?;

    let diff_queries = extract_diff_sibling_queries(&repo_root, &spec, &changed);
    let mut pkg_cache = FxHashMap::default();
    let mut sibling_candidates = Vec::new();
    for dq in diff_queries {
        if dq.query_leaf_count < 15 {
            continue;
        }
        let mut hits = query_diff_siblings(&repo_root, &index, &dq, 5, 0.65, false, &mut pkg_cache);
        hits.retain(|h| h.jaccard >= 0.22 && !matches!(h.fix_status.as_deref(), Some("seen")));
        if !hits.is_empty() {
            sibling_candidates.push(SiblingQuerySection {
                label: dq.unit_name,
                source_path: Some(dq.rel_path),
                line_start: Some(dq.before_line_start),
                line_end: Some(dq.before_line_end),
                query_leaf_count: dq.query_leaf_count,
                has_fix_delta: !dq.added_fix_features.is_empty(),
                hits,
            });
        }
    }

    let mut touched_units = Vec::new();
    for cf in &changed {
        for h in &cf.hunks {
            touched_units.extend(index.units_overlapping(&cf.rel_path, h.new_start, h.new_end));
        }
    }
    touched_units.sort_unstable();
    touched_units.dedup();

    let drift_clusters = if touched_units.is_empty() {
        Vec::new()
    } else {
        index.find_drift(&DriftOptions {
            cross_package_only: true,
            min_sim: 0.68,
            max_sim: 1.0,
            min_leaves: 25,
            min_logic_nodes: 3,
            top: 10,
            seed_units: Some(touched_units),
        })
    };

    let report = ReviewReport {
        diff_label,
        stats: index.stats.clone(),
        sibling_candidates,
        drift_clusters,
    };

    let rendered = if args.common.json {
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    } else {
        render_review_markdown(&report)
    };

    if let Some(ref out_path) = args.out {
        fs::write(out_path, &rendered)
            .map_err(|e| format!("failed to write `{}`: {e}", out_path.display()))?;
    }
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn run_siblings(args: SiblingsArgs) -> Result<(), String> {
    let (repo_root, index) = build_index(&args.common, 10)?;

    let sections = if let Some(ref span_arg) = args.span {
        let (rel_path, line_start, line_end) = parse_span_arg(span_arg)?;
        let abs_path = repo_root.join(&rel_path);
        let source = fs::read_to_string(&abs_path).map_err(|e| {
            format!(
                "cannot read `{}`: {e}. Pass a path relative to `--repo`.",
                abs_path.display()
            )
        })?;
        let q = extract_span_query(&source, &abs_path, line_start, line_end).ok_or_else(|| {
            format!(
                "no TS/JS tokens found in {rel_path}:{line_start}-{line_end}. Expand the range to include a statement or function body."
            )
        })?;

        let cross_pkg = if args.cross_package {
            let mut cache = FxHashMap::default();
            Some(detect_package(&repo_root, &abs_path, &mut cache))
        } else {
            None
        };

        let hits = index.find_siblings(&SiblingQuery {
            features: &q.features,
            feature_counts: Some(&q.feature_counts),
            added_fix_features: None,
            excludes: vec![ExcludeSpan {
                rel_path: rel_path.clone(),
                line_start,
                line_end,
                shifted_self_name: None,
            }],
            top: args.top,
            min_score: args.min_score,
            cross_package_only: cross_pkg,
        });

        vec![SiblingQuerySection {
            label: format!("span {rel_path}:{line_start}-{line_end}"),
            source_path: Some(rel_path),
            line_start: Some(line_start),
            line_end: Some(line_end),
            query_leaf_count: q.leaf_count,
            has_fix_delta: false,
            hits,
        }]
    } else {
        let (spec, _) = resolve_diff_spec(args.diff.as_deref(), args.commit.as_deref());
        let changed = collect_changed_files(&repo_root, &spec, args.common.include_tests)?;
        let diff_queries = extract_diff_sibling_queries(&repo_root, &spec, &changed);

        let mut pkg_cache = FxHashMap::default();
        diff_queries
            .into_iter()
            .map(|dq| {
                let hits = query_diff_siblings(
                    &repo_root,
                    &index,
                    &dq,
                    args.top,
                    args.min_score,
                    args.cross_package,
                    &mut pkg_cache,
                );
                SiblingQuerySection {
                    label: dq.unit_name,
                    source_path: Some(dq.rel_path),
                    line_start: Some(dq.before_line_start),
                    line_end: Some(dq.before_line_end),
                    query_leaf_count: dq.query_leaf_count,
                    has_fix_delta: !dq.added_fix_features.is_empty(),
                    hits,
                }
            })
            .collect()
    };

    let report = SiblingsReport {
        stats: index.stats.clone(),
        sections,
    };

    if args.common.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
    } else {
        print_siblings_human(&repo_root, &report, args.show_code, DEFAULT_MAX_LINES);
    }
    Ok(())
}

fn run_drift(args: DriftArgs) -> Result<(), String> {
    let (repo_root, index) = build_index(&args.common, 30)?;

    let seed_units = if args.diff.is_some() || args.commit.is_some() {
        let (spec, _) = resolve_diff_spec(args.diff.as_deref(), args.commit.as_deref());
        let changed = collect_changed_files(&repo_root, &spec, args.common.include_tests)?;
        let mut seeds = Vec::new();
        for cf in &changed {
            for h in &cf.hunks {
                seeds.extend(index.units_overlapping(&cf.rel_path, h.new_start, h.new_end));
            }
        }
        seeds.sort_unstable();
        seeds.dedup();
        Some(seeds)
    } else {
        None
    };

    let clusters = index.find_drift(&DriftOptions {
        cross_package_only: !args.same_package,
        min_sim: args.min_sim,
        max_sim: args.max_sim,
        min_leaves: 30,
        min_logic_nodes: 3,
        top: args.top,
        seed_units,
    });

    let report = DriftReport {
        stats: index.stats.clone(),
        clusters,
    };

    if args.common.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
    } else {
        print_drift_human(&repo_root, &report, args.show_code, DEFAULT_MAX_LINES);
    }
    Ok(())
}

fn run_sweep(args: SweepArgs) -> Result<(), String> {
    let (repo_root, index) = build_index(&args.common, 10)?;
    let grep_pattern = if args.all_commits {
        None
    } else {
        Some(args.grep.as_deref().unwrap_or("^fix"))
    };
    let commits = collect_sweep_commits(&repo_root, args.since.as_deref(), grep_pattern, args.limit)?;

    if !args.common.json {
        eprintln!("sweeping {} commit(s) against current HEAD...", commits.len());
    }

    let include_tests = args.common.include_tests;
    let per_commit: Vec<(usize, Vec<SweepFinding>)> = commits
        .par_iter()
        .map(|cm| {
            let spec = DiffSpec::from_commit(&cm.sha);
            let Ok(changed) = collect_changed_files(&repo_root, &spec, include_tests) else {
                return (0, Vec::new());
            };
            let diff_queries = extract_diff_sibling_queries(&repo_root, &spec, &changed);

            let mut pkg_cache = FxHashMap::default();
            let mut evaluated = 0usize;
            let mut commit_findings = Vec::new();

            for dq in diff_queries {
                if dq.query_leaf_count < 18 || dq.added_fix_features.is_empty() {
                    continue;
                }
                evaluated += 1;

                let hits = query_diff_siblings(
                    &repo_root,
                    &index,
                    &dq,
                    3,
                    args.min_score,
                    args.cross_package,
                    &mut pkg_cache,
                );

                for hit in hits {
                    if hit.jaccard < 0.25 {
                        continue;
                    }
                    if !matches!(hit.fix_status.as_deref(), Some("not_seen" | "partial")) {
                        continue;
                    }
                    commit_findings.push(SweepFinding {
                        commit_sha: cm.sha.clone(),
                        commit_date: cm.date.clone(),
                        commit_subject: cm.subject.clone(),
                        source_path: dq.rel_path.clone(),
                        source_unit: dq.unit_name.clone(),
                        source_line_start: dq.before_line_start,
                        source_line_end: dq.before_line_end,
                        sibling: hit,
                    });
                }
            }
            (evaluated, commit_findings)
        })
        .collect();

    let queries_evaluated: usize = per_commit.iter().map(|(e, _)| *e).sum();
    let mut all_findings: Vec<SweepFinding> = per_commit.into_iter().flat_map(|(_, f)| f).collect();

    all_findings.sort_by(|a, b| {
        sweep_score(b)
            .partial_cmp(&sweep_score(a))
            .unwrap_or(Ordering::Equal)
    });

    let mut seen_target: FxHashMap<(String, u32, u32), ()> = FxHashMap::default();
    let mut deduped = Vec::new();
    for f in all_findings {
        let key = (f.sibling.rel_path.clone(), f.sibling.line_start, f.sibling.line_end);
        if seen_target.insert(key, ()).is_none() {
            deduped.push(f);
            if deduped.len() >= args.max_findings {
                break;
            }
        }
    }

    let report = SweepReport {
        stats: index.stats.clone(),
        commits_scanned: commits.len(),
        queries_evaluated,
        findings: deduped,
    };

    if args.common.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
    } else {
        print_sweep_human(&repo_root, &report, args.show_code, DEFAULT_MAX_LINES);
    }
    Ok(())
}

fn sweep_score(f: &SweepFinding) -> f64 {
    let not_seen_boost = match f.sibling.fix_status.as_deref() {
        Some("not_seen") => 1.25,
        _ => 1.0,
    };
    let fp = f.sibling.fix_present.unwrap_or(0.5);
    (f.sibling.containment * 0.65 + f.sibling.jaccard * 0.35) * (1.0 - 0.4 * fp) * not_seen_boost
}

fn parse_span_arg(raw: &str) -> Result<(String, u32, u32), String> {
    let (path_part, range_part) = raw.rsplit_once(':').ok_or_else(|| {
        format!(
            "invalid --span `{raw}`: expected `path/to/file.ts:start-end` (for example `src/retry.ts:26-63`)"
        )
    })?;
    let (s_str, e_str) = match range_part.split_once('-') {
        Some((a, b)) => (a, b),
        None => (range_part, range_part),
    };
    let start: u32 = s_str
        .parse()
        .map_err(|_| format!("invalid start line `{s_str}` in --span `{raw}`"))?;
    let end: u32 = e_str
        .parse()
        .map_err(|_| format!("invalid end line `{e_str}` in --span `{raw}`"))?;
    if start == 0 || end < start {
        return Err(format!("invalid line range `{start}-{end}` in --span `{raw}`"));
    }
    Ok((path_part.replace('\\', "/"), start, end))
}
