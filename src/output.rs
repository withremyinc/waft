use std::fs;
use std::io::IsTerminal;
use std::path::Path;

use rustc_hash::FxHashSet;
use serde::Serialize;

use crate::index::{DriftCluster, IndexStats, SiblingHit};

#[derive(Debug, Clone, Serialize)]
pub struct SiblingQuerySection {
    pub label: String,
    pub source_path: Option<String>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub query_leaf_count: u32,
    pub has_fix_delta: bool,
    pub hits: Vec<SiblingHit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SiblingsReport {
    pub stats: IndexStats,
    pub sections: Vec<SiblingQuerySection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DriftReport {
    pub stats: IndexStats,
    pub clusters: Vec<DriftCluster>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SweepFinding {
    pub commit_sha: String,
    pub commit_date: String,
    pub commit_subject: String,
    pub source_path: String,
    pub source_unit: String,
    pub source_line_start: u32,
    pub source_line_end: u32,
    pub sibling: SiblingHit,
}

#[derive(Debug, Clone, Serialize)]
pub struct SweepReport {
    pub stats: IndexStats,
    pub commits_scanned: usize,
    pub queries_evaluated: usize,
    pub findings: Vec<SweepFinding>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewReport {
    pub diff_label: String,
    pub stats: IndexStats,
    pub sibling_candidates: Vec<SiblingQuerySection>,
    pub drift_clusters: Vec<DriftCluster>,
}

struct Ansi {
    enabled: bool,
}

impl Ansi {
    fn stdout() -> Self {
        Self {
            enabled: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn bold(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() }
    }

    fn dim(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[2m{s}\x1b[0m") } else { s.to_string() }
    }

    fn cyan(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[36m{s}\x1b[0m") } else { s.to_string() }
    }

    fn green(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[32m{s}\x1b[0m") } else { s.to_string() }
    }

    fn yellow(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[33m{s}\x1b[0m") } else { s.to_string() }
    }

    fn red(&self, s: &str) -> String {
        if self.enabled { format!("\x1b[31m{s}\x1b[0m") } else { s.to_string() }
    }
}

fn format_fix_badge(c: &Ansi, status: Option<&str>, present: Option<f64>) -> String {
    match (status, present) {
        (Some("not_seen"), Some(fp)) => {
            format!(" {}", c.red(&format!("[fix delta not seen {:.0}%]", fp * 100.0)))
        }
        (Some("partial"), Some(fp)) => {
            format!(" {}", c.yellow(&format!("[fix delta partial {:.0}%]", fp * 100.0)))
        }
        (Some("seen"), Some(fp)) => {
            format!(" {}", c.green(&format!("[fix delta seen {:.0}%]", fp * 100.0)))
        }
        _ => String::new(),
    }
}

pub fn print_siblings_human(
    repo_root: &Path,
    report: &SiblingsReport,
    show_code: bool,
    max_lines: usize,
) {
    let c = Ansi::stdout();
    let mut total_hits = 0usize;
    let mut skipped_empty = 0usize;

    for sec in &report.sections {
        total_hits += sec.hits.len();
        if sec.hits.is_empty() {
            skipped_empty += 1;
            continue;
        }
        let header = match (&sec.source_path, sec.line_start, sec.line_end) {
            (Some(p), Some(ls), Some(le)) => format!("{} ({p}:{ls}-{le})", sec.label),
            _ => sec.label.clone(),
        };
        println!("{} {}", c.bold("Query:"), c.cyan(&header));

        for (i, hit) in sec.hits.iter().enumerate() {
            let fix_badge = format_fix_badge(&c, hit.fix_status.as_deref(), hit.fix_present);

            println!(
                "  {}. {} {}:{}–{}  {}  {}{}",
                i + 1,
                c.bold(&hit.name),
                c.cyan(&hit.rel_path),
                hit.line_start,
                hit.line_end,
                c.dim(&format!("[{}]", hit.package)),
                c.green(&format!("match {:.0}%", hit.containment * 100.0)),
                fix_badge,
            );
            println!(
                "     {}",
                c.dim(&format!(
                    "jaccard {:.0}% · {} leaves · matched lines: {}",
                    hit.jaccard * 100.0,
                    hit.leaf_count,
                    compress_line_ranges(&hit.matched_lines),
                ))
            );

            if show_code {
                print_annotated_excerpt(
                    repo_root,
                    &hit.rel_path,
                    hit.line_start,
                    hit.line_end,
                    &hit.matched_lines,
                    &hit.extra_lines,
                    max_lines,
                    &c,
                    '=',
                    '~',
                );
            }
        }
        println!();
    }

    if report.sections.is_empty() {
        println!("{}", c.dim("No changed functions or snippets found to query."));
    } else if total_hits == 0 {
        println!(
            "{}",
            c.dim(&format!(
                "No siblings matched across {} queried function(s) (try lowering --min-score).",
                report.sections.len()
            ))
        );
    } else if skipped_empty > 0 {
        println!(
            "{}",
            c.dim(&format!(
                "({skipped_empty} other queried function{} had no siblings above threshold)",
                if skipped_empty == 1 { "" } else { "s" }
            ))
        );
    }
}

pub fn print_drift_human(repo_root: &Path, report: &DriftReport, show_code: bool, max_lines: usize) {
    let c = Ansi::stdout();

    if report.clusters.is_empty() {
        println!("{}", c.dim("No duplicated or drifted clusters found with the current thresholds."));
        return;
    }

    for (idx, cluster) in report.clusters.iter().enumerate() {
        let kind = if cluster.min_similarity >= 0.96 {
            c.yellow("NEAR-EXACT DUPLICATE")
        } else {
            c.red("DRIFTED CLUSTER")
        };

        println!(
            "{} #{}  {}  avg-sim {:.0}%  shared-core {:.0}%  ({} copies across {} pkg{})",
            kind,
            idx + 1,
            c.dim(&format!("[{}]", cluster.packages.join(", "))),
            cluster.avg_similarity * 100.0,
            cluster.shared_feature_ratio * 100.0,
            cluster.members.len(),
            cluster.packages.len(),
            if cluster.packages.len() == 1 { "" } else { "s" },
        );

        for (m_idx, m) in cluster.members.iter().enumerate() {
            let sim_str = if m_idx == 0 {
                "seed".to_string()
            } else {
                format!("sim {:.0}%", m.sim_to_seed * 100.0)
            };
            let div_str = if m.divergent_lines.is_empty() {
                "no divergent lines".to_string()
            } else {
                format!("divergent lines: {}", compress_line_ranges(&m.divergent_lines))
            };
            println!(
                "  - {} {}:{}–{} {}  ({})",
                c.bold(&m.name),
                c.cyan(&m.rel_path),
                m.line_start,
                m.line_end,
                c.dim(&format!("[{}]", m.package)),
                c.dim(&format!("{sim_str} · {} leaves · {div_str}", m.leaf_count)),
            );

            if show_code {
                print_annotated_excerpt(
                    repo_root,
                    &m.rel_path,
                    m.line_start,
                    m.line_end,
                    &m.shared_lines,
                    &m.divergent_lines,
                    max_lines,
                    &c,
                    ' ',
                    '!',
                );
            }
        }
        println!();
    }
}

pub fn print_sweep_human(
    repo_root: &Path,
    report: &SweepReport,
    show_code: bool,
    max_lines: usize,
) {
    let c = Ansi::stdout();
    if report.findings.is_empty() {
        println!(
            "{}",
            c.dim(&format!(
                "Swept {} commit(s) ({} queried functions): no sibling candidates above threshold.",
                report.commits_scanned, report.queries_evaluated
            ))
        );
        return;
    }

    println!(
        "{}\n",
        c.dim(&format!(
            "Swept {} commit(s) ({} queried functions) → {} sibling candidate(s):",
            report.commits_scanned,
            report.queries_evaluated,
            report.findings.len()
        ))
    );

    for (idx, f) in report.findings.iter().enumerate() {
        let short_sha = &f.commit_sha[..f.commit_sha.len().min(10)];
        let fix_badge = format_fix_badge(
            &c,
            f.sibling.fix_status.as_deref(),
            f.sibling.fix_present,
        );

        println!(
            "{}. {} {} {}",
            idx + 1,
            c.bold(short_sha),
            c.dim(&f.commit_date),
            f.commit_subject
        );
        println!(
            "   {} {} ({}:{}-{})",
            c.dim("modified:"),
            f.source_unit,
            f.source_path,
            f.source_line_start,
            f.source_line_end,
        );
        println!(
            "   {} {} {}:{}–{} {}  {}{}",
            c.dim("sibling:"),
            c.bold(&f.sibling.name),
            c.cyan(&f.sibling.rel_path),
            f.sibling.line_start,
            f.sibling.line_end,
            c.dim(&format!("[{}]", f.sibling.package)),
            c.green(&format!(
                "match {:.0}% · jaccard {:.0}%",
                f.sibling.containment * 100.0,
                f.sibling.jaccard * 100.0
            )),
            fix_badge,
        );

        if show_code {
            print_annotated_excerpt(
                repo_root,
                &f.sibling.rel_path,
                f.sibling.line_start,
                f.sibling.line_end,
                &f.sibling.matched_lines,
                &f.sibling.extra_lines,
                max_lines,
                &c,
                '=',
                '~',
            );
        }
        println!();
    }
}

pub fn render_review_markdown(report: &ReviewReport) -> String {
    let mut out = String::new();
    let total_siblings: usize = report.sibling_candidates.iter().map(|s| s.hits.len()).sum();

    out.push_str(&format!(
        "## waft Structural Review (`{}`)\n\n",
        report.diff_label
    ));
    out.push_str(&format!(
        "_Indexed {} functions across {} files ({} packages) in {}ms. Structural retrieval leads only; inspect cited files to verify whether the change applies._\n\n",
        report.stats.units_indexed,
        report.stats.files_discovered,
        report.stats.packages,
        report.stats.parse_ms + report.stats.index_ms
    ));

    if total_siblings == 0 && report.drift_clusters.is_empty() {
        out.push_str(
            "No sibling candidates or cross-package duplicated/drifted helpers detected for this diff.\n",
        );
        return out;
    }

    if total_siblings > 0 {
        out.push_str("### 1. Sibling Candidates (Pre-Fix Match, Fix Delta Not Seen)\n\n");
        for sec in &report.sibling_candidates {
            if sec.hits.is_empty() {
                continue;
            }
            let src_loc = match (&sec.source_path, sec.line_start, sec.line_end) {
                (Some(p), Some(s), Some(e)) => format!("`{p}:{s}-{e}`"),
                _ => String::new(),
            };
            out.push_str(&format!("- **Modified:** `{}` {src_loc}\n", sec.label));
            for hit in &sec.hits {
                let fix_str = match (hit.fix_status.as_deref(), hit.fix_present) {
                    (Some("not_seen"), Some(fp)) => {
                        format!(" · fix delta not seen ({:.0}%)", fp * 100.0)
                    }
                    (Some("partial"), Some(fp)) => {
                        format!(" · fix delta partial ({:.0}%)", fp * 100.0)
                    }
                    _ => String::new(),
                };
                out.push_str(&format!(
                    "  - `{}` in `{}:{}-{}` (`{}`) — pre-fix match {:.0}%, jaccard {:.0}%{fix_str} (matched lines: {})\n",
                    hit.name,
                    hit.rel_path,
                    hit.line_start,
                    hit.line_end,
                    hit.package,
                    hit.containment * 100.0,
                    hit.jaccard * 100.0,
                    compress_line_ranges(&hit.matched_lines),
                ));
            }
        }
        out.push('\n');
    }

    if !report.drift_clusters.is_empty() {
        out.push_str("### 2. Cross-Package Duplicated / Drifted Helpers Touched by This PR\n\n");
        for cluster in &report.drift_clusters {
            let label = if cluster.min_similarity >= 0.96 {
                "Near-exact duplicate"
            } else {
                "Drifted copy"
            };
            out.push_str(&format!(
                "- **{label}** (avg-sim {:.0}%, shared-core {:.0}%, packages: {})\n",
                cluster.avg_similarity * 100.0,
                cluster.shared_feature_ratio * 100.0,
                cluster.packages.join(", "),
            ));
            for m in &cluster.members {
                let div = if m.divergent_lines.is_empty() {
                    "no divergent lines".to_string()
                } else {
                    format!("divergent: {}", compress_line_ranges(&m.divergent_lines))
                };
                out.push_str(&format!(
                    "  - `{}` in `{}:{}-{}` (`{}`) — {div}\n",
                    m.name, m.rel_path, m.line_start, m.line_end, m.package
                ));
            }
        }
        out.push('\n');
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn print_annotated_excerpt(
    repo_root: &Path,
    rel_path: &str,
    line_start: u32,
    line_end: u32,
    matched_lines: &[u32],
    unmatched_lines: &[u32],
    max_lines: usize,
    c: &Ansi,
    matched_marker: char,
    unmatched_marker: char,
) {
    let Ok(source) = fs::read_to_string(repo_root.join(rel_path)) else {
        return;
    };
    let lines: Vec<&str> = source.lines().collect();
    let matched: FxHashSet<u32> = matched_lines.iter().copied().collect();
    let unmatched: FxHashSet<u32> = unmatched_lines.iter().copied().collect();

    let s = line_start.saturating_sub(1) as usize;
    let e = (line_end as usize).min(lines.len());
    let total = e.saturating_sub(s);
    let shown = total.min(max_lines);

    for offset in 0..shown {
        let lineno = (s + offset + 1) as u32;
        let text = lines[s + offset];
        let is_match = matched.contains(&lineno);
        let is_unmatch = unmatched.contains(&lineno);
        let (marker, style_match, style_unmatch) = if unmatched_marker == '!' {
            if is_unmatch {
                ('!', false, true)
            } else {
                (' ', false, false)
            }
        } else if is_match {
            (matched_marker, true, false)
        } else if is_unmatch {
            (unmatched_marker, false, true)
        } else {
            (' ', false, false)
        };
        let prefix = format!("     {lineno:>5} {marker} ");
        if style_match {
            println!("{}{}", c.green(&prefix), text);
        } else if style_unmatch {
            println!("{}{}", c.yellow(&prefix), text);
        } else {
            println!("{}{}", c.dim(&prefix), c.dim(text));
        }
    }
    if total > shown {
        println!(
            "     {}",
            c.dim(&format!("... ({} more lines omitted; pass --max-lines to expand)", total - shown))
        );
    }
}

pub fn compress_line_ranges(lines: &[u32]) -> String {
    if lines.is_empty() {
        return "-".to_string();
    }
    let mut parts = Vec::new();
    let mut start = lines[0];
    let mut prev = lines[0];
    for &l in &lines[1..] {
        if l == prev + 1 {
            prev = l;
        } else {
            parts.push(if start == prev {
                format!("L{start}")
            } else {
                format!("L{start}-{prev}")
            });
            start = l;
            prev = l;
        }
    }
    parts.push(if start == prev {
        format!("L{start}")
    } else {
        format!("L{start}-{prev}")
    });
    if parts.len() > 8 {
        let head = parts[..7].join(", ");
        format!("{head}, +{} more", parts.len() - 7)
    } else {
        parts.join(", ")
    }
}
