use std::cmp::Ordering;
use std::fs;
use std::time::Instant;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::extract::{ExtractOptions, ExtractedUnit, LineIndex, extract_file_units};
use crate::spt::LeafFeatures;
use crate::walk::SourceFile;

#[derive(Debug, Clone, Serialize)]
pub struct IndexStats {
    pub files_discovered: usize,
    pub files_with_units: usize,
    pub units_indexed: usize,
    pub unique_features: usize,
    pub packages: usize,
    pub parse_ms: u64,
    pub index_ms: u64,
}

#[derive(Debug, Clone)]
pub struct IndexedUnit {
    pub id: u32,
    pub file_idx: u32,
    pub pkg_id: u32,
    pub name: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub line_start: u32,
    pub line_end: u32,
    pub leaf_count: u32,
    pub logic_nodes: u32,
    pub features: Vec<u64>,
    pub idf_weight_sum: f64,
}

pub struct CorpusIndex {
    pub files: Vec<SourceFile>,
    pub packages: Vec<String>,
    pub units: Vec<IndexedUnit>,
    pub postings: FxHashMap<u64, Vec<u32>>,
    pub idf_map: FxHashMap<u64, f64>,
    pub default_idf: f64,
    pub stats: IndexStats,
}

#[derive(Debug, Clone)]
pub struct ExcludeSpan {
    pub rel_path: String,
    pub line_start: u32,
    pub line_end: u32,
    /// Optional function name for suppressing shifted-line self-matches on historical commits.
    pub shifted_self_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SiblingQuery<'a> {
    pub features: &'a [u64],
    pub feature_counts: Option<&'a FxHashMap<u64, u32>>,
    pub added_fix_features: Option<&'a [u64]>,
    pub excludes: Vec<ExcludeSpan>,
    pub top: usize,
    pub min_score: f64,
    pub cross_package_only: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SiblingHit {
    pub rel_path: String,
    pub package: String,
    pub name: String,
    pub line_start: u32,
    pub line_end: u32,
    pub leaf_count: u32,
    pub containment: f64,
    pub jaccard: f64,
    pub fix_present: Option<f64>,
    pub fix_status: Option<String>,
    pub matched_lines: Vec<u32>,
    pub extra_lines: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct DriftOptions {
    pub cross_package_only: bool,
    pub min_sim: f64,
    pub max_sim: f64,
    pub min_leaves: u32,
    pub min_logic_nodes: u32,
    pub top: usize,
    /// Optional subset of unit IDs to seed drift search (e.g., functions touched in a PR diff).
    pub seed_units: Option<Vec<u32>>,
}

impl Default for DriftOptions {
    fn default() -> Self {
        Self {
            cross_package_only: true,
            min_sim: 0.65,
            max_sim: 0.99,
            min_leaves: 30,
            min_logic_nodes: 3,
            top: 20,
            seed_units: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DriftMember {
    pub rel_path: String,
    pub package: String,
    pub name: String,
    pub line_start: u32,
    pub line_end: u32,
    pub leaf_count: u32,
    pub sim_to_seed: f64,
    pub shared_lines: Vec<u32>,
    pub divergent_lines: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DriftCluster {
    pub avg_similarity: f64,
    pub min_similarity: f64,
    pub max_similarity: f64,
    pub shared_feature_ratio: f64,
    pub packages: Vec<String>,
    pub members: Vec<DriftMember>,
}

impl CorpusIndex {
    pub fn build(files: Vec<SourceFile>, opts: ExtractOptions) -> Self {
        let t0 = Instant::now();

        let parsed_per_file: Vec<(u32, Vec<ExtractedUnit>)> = files
            .par_iter()
            .enumerate()
            .filter_map(|(idx, sf)| {
                let source = fs::read_to_string(&sf.abs_path).ok()?;
                let units = extract_file_units(&source, &sf.abs_path, opts);
                if units.is_empty() {
                    None
                } else {
                    Some((idx as u32, units))
                }
            })
            .collect();

        let parse_ms = t0.elapsed().as_millis() as u64;
        let t1 = Instant::now();

        // Map package names to dense u32 IDs.
        let mut pkg_to_id: FxHashMap<String, u32> = FxHashMap::default();
        let mut packages: Vec<String> = Vec::new();
        let file_pkg_ids: Vec<u32> = files
            .iter()
            .map(|sf| {
                if let Some(&id) = pkg_to_id.get(&sf.package) {
                    id
                } else {
                    let id = packages.len() as u32;
                    packages.push(sf.package.clone());
                    pkg_to_id.insert(sf.package.clone(), id);
                    id
                }
            })
            .collect();

        let files_with_units = parsed_per_file.len();
        let total_units: usize = parsed_per_file.iter().map(|(_, u)| u.len()).sum();

        let mut units: Vec<IndexedUnit> = Vec::with_capacity(total_units);
        let mut postings: FxHashMap<u64, Vec<u32>> = FxHashMap::default();

        for (file_idx, file_units) in parsed_per_file {
            let pkg_id = file_pkg_ids[file_idx as usize];
            for eu in file_units {
                let unit_id = units.len() as u32;
                for &f in &eu.features {
                    postings.entry(f).or_default().push(unit_id);
                }
                units.push(IndexedUnit {
                    id: unit_id,
                    file_idx,
                    pkg_id,
                    name: eu.name,
                    byte_start: eu.byte_start,
                    byte_end: eu.byte_end,
                    line_start: eu.line_start,
                    line_end: eu.line_end,
                    leaf_count: eu.leaf_count,
                    logic_nodes: eu.logic_nodes,
                    features: eu.features,
                    idf_weight_sum: 0.0,
                });
            }
        }

        let n_units = units.len().max(1) as f64;
        let default_idf = (n_units + 1.0).ln() + 1.0;

        let mut idf_map: FxHashMap<u64, f64> =
            FxHashMap::with_capacity_and_hasher(postings.len(), Default::default());
        for (&feat, list) in &postings {
            let df = list.len() as f64;
            let idf = ((n_units + 1.0) / (df + 1.0)).ln() + 1.0;
            idf_map.insert(feat, idf);
        }

        units.par_iter_mut().for_each(|u| {
            u.idf_weight_sum = u
                .features
                .iter()
                .map(|f| idf_map.get(f).copied().unwrap_or(default_idf))
                .sum();
        });

        let index_ms = t1.elapsed().as_millis() as u64;
        let stats = IndexStats {
            files_discovered: files.len(),
            files_with_units,
            units_indexed: units.len(),
            unique_features: postings.len(),
            packages: packages.len(),
            parse_ms,
            index_ms,
        };

        Self {
            files,
            packages,
            units,
            postings,
            idf_map,
            default_idf,
            stats,
        }
    }

    #[inline]
    pub fn idf(&self, feature: u64) -> f64 {
        self.idf_map.get(&feature).copied().unwrap_or(self.default_idf)
    }

    /// Find units overlapping a given relative path and 1-based line range.
    pub fn units_overlapping(&self, rel_path: &str, line_start: u32, line_end: u32) -> Vec<u32> {
        self.units
            .iter()
            .filter(|u| {
                self.files[u.file_idx as usize].rel_path == rel_path
                    && u.line_start <= line_end
                    && u.line_end >= line_start
            })
            .map(|u| u.id)
            .collect()
    }

    /// Phase I (IDF-weighted inverted index) + Phase II (Aroma greedy Prune + diff fix check).
    pub fn find_siblings(&self, query: &SiblingQuery<'_>) -> Vec<SiblingHit> {
        if query.features.is_empty() || self.units.is_empty() {
            return Vec::new();
        }

        let mut q_features: Vec<u64> = query.features.to_vec();
        q_features.sort_unstable();
        q_features.dedup();

        let q_weight: f64 = q_features.iter().map(|&f| self.idf(f)).sum();
        if q_weight <= 0.0 {
            return Vec::new();
        }

        // Phase I: accumulate IDF overlap across postings lists.
        let max_phase1_df = (self.units.len() as f64 * 0.45).max(500.0) as usize;
        let has_non_stop = q_features
            .iter()
            .any(|f| self.postings.get(f).is_some_and(|p| p.len() <= max_phase1_df));

        let mut scores: FxHashMap<u32, f64> = FxHashMap::default();
        for &f in &q_features {
            if let Some(list) = self.postings.get(&f) {
                if has_non_stop && list.len() > max_phase1_df {
                    continue;
                }
                let w = self.idf(f);
                for &uid in list {
                    *scores.entry(uid).or_insert(0.0) += w;
                }
            }
        }

        let mut phase1: Vec<(u32, f64)> = scores
            .into_iter()
            .filter_map(|(uid, approx_overlap)| {
                let u = &self.units[uid as usize];
                let sf = &self.files[u.file_idx as usize];
                if let Some(ref exclude_pkg) = query.cross_package_only
                    && &sf.package == exclude_pkg
                {
                    return None;
                }
                if is_excluded(sf.rel_path.as_str(), u.line_start, u.line_end, &query.excludes) {
                    return None;
                }
                let score = approx_overlap / q_weight;
                if score >= query.min_score * 0.65 {
                    Some((uid, score))
                } else {
                    None
                }
            })
            .collect();

        phase1.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| self.units[a.0 as usize].leaf_count.cmp(&self.units[b.0 as usize].leaf_count))
        });

        // Deduplicate overlapping spans within the same file before Phase II.
        let phase1_cap = (query.top * 10).max(120);
        let deduped = self.dedup_overlapping_units(phase1, phase1_cap);
        if deduped.is_empty() {
            return Vec::new();
        }

        // Phase II: re-parse only the files containing top candidates with per-leaf spans,
        // then run Aroma's greedy Prune (Algorithm 1) for exact containment & line attribution.
        let mut by_file: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        for (uid, _) in &deduped {
            by_file
                .entry(self.units[*uid as usize].file_idx)
                .or_default()
                .push(*uid);
        }

        let q_target: FxHashMap<u64, (f64, u32)> = q_features
            .iter()
            .map(|&f| {
                let count = query
                    .feature_counts
                    .and_then(|c| c.get(&f).copied())
                    .unwrap_or(1)
                    .max(1);
                (f, (self.idf(f), count))
            })
            .collect();
        let q_multiset_weight: f64 = q_target.values().map(|&(w, c)| w * (c as f64)).sum();

        let added_fix_info: Option<(Vec<u64>, f64)> = query.added_fix_features.and_then(|af| {
            if af.is_empty() {
                return None;
            }
            let mut dedup = af.to_vec();
            dedup.sort_unstable();
            dedup.dedup();
            let w: f64 = dedup.iter().map(|&f| self.idf(f)).sum();
            if w > 0.0 { Some((dedup, w)) } else { None }
        });

        let file_groups: Vec<(u32, Vec<u32>)> = by_file.into_iter().collect();

        let mut hits: Vec<SiblingHit> = file_groups
            .par_iter()
            .flat_map(|(file_idx, uids)| {
                let sf = &self.files[*file_idx as usize];
                let Ok(source) = fs::read_to_string(&sf.abs_path) else {
                    return Vec::new();
                };
                let line_index = LineIndex::new(&source);
                let detailed_units = extract_file_units(
                    &source,
                    &sf.abs_path,
                    ExtractOptions {
                        min_leaves: 1,
                        retain_leaves: true,
                    },
                );

                let mut out = Vec::new();
                for &uid in uids {
                    let indexed = &self.units[uid as usize];
                    let Some(detailed) = detailed_units.iter().find(|du| {
                        du.byte_start == indexed.byte_start && du.byte_end == indexed.byte_end
                    }) else {
                        continue;
                    };
                    let Some(ref leaves) = detailed.leaves else {
                        continue;
                    };

                    let prune = greedy_prune(&q_target, q_multiset_weight, leaves, &line_index);
                    if prune.containment < query.min_score {
                        continue;
                    }

                    let exact_overlap = weighted_intersection(&q_features, &indexed.features, self);
                    let union_w = q_weight + indexed.idf_weight_sum - exact_overlap;
                    let jaccard = if union_w > 0.0 {
                        exact_overlap / union_w
                    } else {
                        0.0
                    };
                    // Reject scattered cherry-picking across giant unrelated functions unless
                    // containment is genuinely strong.
                    if jaccard < 0.10 && prune.containment < 0.72 {
                        continue;
                    }

                    let (fix_present, fix_status) = match added_fix_info {
                        Some((ref af, af_w)) => {
                            let ov = weighted_intersection(af, &indexed.features, self);
                            let ratio = (ov / af_w).clamp(0.0, 1.0);
                            let status = if ratio < 0.25 {
                                "not_seen"
                            } else if ratio < 0.75 {
                                "partial"
                            } else {
                                "seen"
                            };
                            (Some(ratio), Some(status.to_string()))
                        }
                        None => (None, None),
                    };

                    // Suppress shifted-line self-matches when querying historical commits:
                    // same file, same function name, and the fix is already present (>= 90%).
                    if fix_present.is_some_and(|fp| fp >= 0.90)
                        && query.excludes.iter().any(|ex| {
                            ex.rel_path == sf.rel_path
                                && ex
                                    .shifted_self_name
                                    .as_deref()
                                    .is_some_and(|n| n == indexed.name)
                        })
                    {
                        continue;
                    }

                    out.push(SiblingHit {
                        rel_path: sf.rel_path.clone(),
                        package: sf.package.clone(),
                        name: indexed.name.clone(),
                        line_start: indexed.line_start,
                        line_end: indexed.line_end,
                        leaf_count: indexed.leaf_count,
                        containment: prune.containment,
                        jaccard,
                        fix_present,
                        fix_status,
                        matched_lines: prune.matched_lines,
                        extra_lines: prune.extra_lines,
                    });
                }
                out
            })
            .collect();

        // Rank: primary = containment; if diff-aware, prioritize siblings where the fix is missing/partial;
        // tie-break by Jaccard (tighter structural match over giant wrapper function).
        hits.sort_by(|a, b| {
            let rank_a = sibling_rank_score(a);
            let rank_b = sibling_rank_score(b);
            rank_b
                .partial_cmp(&rank_a)
                .unwrap_or(Ordering::Equal)
                .then_with(|| b.jaccard.partial_cmp(&a.jaccard).unwrap_or(Ordering::Equal))
        });

        hits.truncate(query.top);
        hits
    }

    /// Phase III: find duplicated or drifted function clusters across packages (or seeded by PR diff).
    pub fn find_drift(&self, opts: &DriftOptions) -> Vec<DriftCluster> {
        let mut raw_clusters = self.build_raw_clusters(opts, opts.top * 3);
        if raw_clusters.is_empty() {
            return Vec::new();
        }
        raw_clusters.truncate(opts.top);

        let mut needed_files: FxHashSet<u32> = FxHashSet::default();
        for (_, members) in &raw_clusters {
            for (uid, _) in members {
                needed_files.insert(self.units[*uid as usize].file_idx);
            }
        }

        let parsed_details: FxHashMap<u32, (LineIndex, Vec<ExtractedUnit>)> = needed_files
            .into_par_iter()
            .filter_map(|file_idx| {
                let sf = &self.files[file_idx as usize];
                let source = fs::read_to_string(&sf.abs_path).ok()?;
                let line_index = LineIndex::new(&source);
                let detailed = extract_file_units(
                    &source,
                    &sf.abs_path,
                    ExtractOptions {
                        min_leaves: 1,
                        retain_leaves: true,
                    },
                );
                Some((file_idx, (line_index, detailed)))
            })
            .collect();

        let mut clusters: Vec<DriftCluster> = Vec::with_capacity(raw_clusters.len());
        for (_, members) in raw_clusters {
            // Intersect feature multisets of all members (Aroma Phase III consensus).
            let mut consensus_counts: Option<FxHashMap<u64, u32>> = None;
            for &(uid, _) in &members {
                let u = &self.units[uid as usize];
                let member_counts = parsed_details.get(&u.file_idx).and_then(|(_, dus)| {
                    dus.iter()
                        .find(|d| d.byte_start == u.byte_start && d.byte_end == u.byte_end)
                        .and_then(|d| d.feature_counts.as_ref())
                });
                if let Some(mc) = member_counts {
                    consensus_counts = Some(match consensus_counts {
                        None => mc.clone(),
                        Some(mut prev) => {
                            prev.retain(|f, c| {
                                if let Some(&other_c) = mc.get(f) {
                                    *c = (*c).min(other_c);
                                    *c > 0
                                } else {
                                    false
                                }
                            });
                            prev
                        }
                    });
                }
            }
            let consensus_counts = consensus_counts.unwrap_or_default();

            let consensus_unique_weight: f64 =
                consensus_counts.keys().map(|&f| self.idf(f)).sum();
            let consensus_target: FxHashMap<u64, (f64, u32)> = consensus_counts
                .iter()
                .map(|(&f, &c)| (f, (self.idf(f), c)))
                .collect();
            let consensus_multiset_weight: f64 = consensus_target
                .values()
                .map(|&(w, c)| w * (c as f64))
                .sum();

            let avg_unit_weight: f64 = members
                .iter()
                .map(|(uid, _)| self.units[*uid as usize].idf_weight_sum)
                .sum::<f64>()
                / members.len() as f64;
            let shared_feature_ratio = if avg_unit_weight > 0.0 {
                (consensus_unique_weight / avg_unit_weight).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let non_seed_sims: Vec<f64> = members[1..].iter().map(|&(_, s)| s).collect();
            let avg_similarity =
                non_seed_sims.iter().sum::<f64>() / non_seed_sims.len().max(1) as f64;
            let min_similarity = non_seed_sims
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            let max_similarity = non_seed_sims
                .iter()
                .copied()
                .fold(0.0f64, f64::max);

            let mut pkg_set: Vec<String> = Vec::new();
            let mut drift_members: Vec<DriftMember> = Vec::with_capacity(members.len());

            for &(uid, sim) in &members {
                let u = &self.units[uid as usize];
                let sf = &self.files[u.file_idx as usize];
                if !pkg_set.contains(&sf.package) {
                    pkg_set.push(sf.package.clone());
                }

                let (shared_lines, divergent_lines) = parsed_details
                    .get(&u.file_idx)
                    .and_then(|(li, dus)| {
                        let du = dus.iter().find(|d| {
                            d.byte_start == u.byte_start && d.byte_end == u.byte_end
                        })?;
                        let leaves = du.leaves.as_ref()?;
                        let p = greedy_prune(
                            &consensus_target,
                            consensus_multiset_weight.max(1e-9),
                            leaves,
                            li,
                        );
                        Some((p.matched_lines, p.divergent_lines))
                    })
                    .unwrap_or_default();

                drift_members.push(DriftMember {
                    rel_path: sf.rel_path.clone(),
                    package: sf.package.clone(),
                    name: u.name.clone(),
                    line_start: u.line_start,
                    line_end: u.line_end,
                    leaf_count: u.leaf_count,
                    sim_to_seed: sim,
                    shared_lines,
                    divergent_lines,
                });
            }

            pkg_set.sort();
            clusters.push(DriftCluster {
                avg_similarity,
                min_similarity,
                max_similarity,
                shared_feature_ratio,
                packages: pkg_set,
                members: drift_members,
            });
        }

        clusters
    }

    fn build_raw_clusters(
        &self,
        opts: &DriftOptions,
        max_clusters: usize,
    ) -> Vec<(u32, Vec<(u32, f64)>)> {
        let mut eligible_mask = vec![false; self.units.len()];
        let mut eligible_ids: Vec<u32> = Vec::new();
        for u in &self.units {
            if u.leaf_count >= opts.min_leaves && u.logic_nodes >= opts.min_logic_nodes {
                eligible_mask[u.id as usize] = true;
                eligible_ids.push(u.id);
            }
        }

        if eligible_ids.len() < 2 {
            return Vec::new();
        }

        let mut elig_postings: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        for &uid in &eligible_ids {
            for &f in &self.units[uid as usize].features {
                elig_postings.entry(f).or_default().push(uid);
            }
        }

        let seed_ids: Vec<u32> = match opts.seed_units {
            Some(ref seeds) => seeds
                .iter()
                .copied()
                .filter(|&id| (id as usize) < eligible_mask.len() && eligible_mask[id as usize])
                .collect(),
            None => eligible_ids.clone(),
        };
        let is_seeded = opts.seed_units.is_some();

        let max_df = if is_seeded { 500 } else { 150 };
        let min_sim = opts.min_sim;
        let max_sim = opts.max_sim;
        let cross_pkg = opts.cross_package_only;

        let raw_pairs: Vec<(u32, u32, f64)> = seed_ids
            .par_iter()
            .flat_map(|&u_id| {
                let u = &self.units[u_id as usize];
                let mut acc: FxHashMap<u32, f64> = FxHashMap::default();
                let mut skipped_weight = 0.0f64;

                for &f in &u.features {
                    let Some(list) = elig_postings.get(&f) else {
                        continue;
                    };
                    if list.len() < 2 {
                        continue;
                    }
                    let w = self.idf(f);
                    if list.len() > max_df {
                        skipped_weight += w;
                        continue;
                    }
                    for &v_id in list {
                        if v_id == u_id {
                            continue;
                        }
                        if !is_seeded && v_id < u_id {
                            continue;
                        }
                        let v = &self.units[v_id as usize];
                        if cross_pkg && v.pkg_id == u.pkg_id {
                            continue;
                        }
                        if v.file_idx == u.file_idx
                            && spans_overlap(u.line_start, u.line_end, v.line_start, v.line_end)
                        {
                            continue;
                        }
                        *acc.entry(v_id).or_insert(0.0) += w;
                    }
                }

                let mut pairs = Vec::new();
                for (v_id, partial_overlap) in acc {
                    let v = &self.units[v_id as usize];
                    let upper_overlap = (partial_overlap + skipped_weight)
                        .min(u.idf_weight_sum)
                        .min(v.idf_weight_sum);
                    let denom_lb = u.idf_weight_sum.max(v.idf_weight_sum);
                    if denom_lb <= 0.0 || upper_overlap / denom_lb < min_sim * 0.9 {
                        continue;
                    }

                    let min_w = u.idf_weight_sum.min(v.idf_weight_sum);
                    let max_w = u.idf_weight_sum.max(v.idf_weight_sum);
                    if max_w <= 0.0 || min_w / max_w < min_sim {
                        continue;
                    }

                    let exact_ov = weighted_intersection(&u.features, &v.features, self);
                    let union_w = u.idf_weight_sum + v.idf_weight_sum - exact_ov;
                    let sim = if union_w > 0.0 { exact_ov / union_w } else { 0.0 };
                    if sim >= min_sim && sim <= max_sim {
                        let (a, b) = if u_id < v_id { (u_id, v_id) } else { (v_id, u_id) };
                        pairs.push((a, b, sim));
                    }
                }
                pairs
            })
            .collect();

        if raw_pairs.is_empty() {
            return Vec::new();
        }

        let mut best_pair: FxHashMap<(u32, u32), f64> = FxHashMap::default();
        for (a, b, sim) in raw_pairs {
            best_pair
                .entry((a, b))
                .and_modify(|s| {
                    if sim > *s {
                        *s = sim;
                    }
                })
                .or_insert(sim);
        }

        let mut adj: FxHashMap<u32, Vec<(u32, f64)>> = FxHashMap::default();
        let mut sorted_edges: Vec<(u32, u32, f64)> = Vec::with_capacity(best_pair.len());
        for ((a, b), sim) in best_pair {
            adj.entry(a).or_default().push((b, sim));
            adj.entry(b).or_default().push((a, sim));
            sorted_edges.push((a, b, sim));
        }

        sorted_edges.sort_by(|x, y| {
            let sx = edge_priority(
                x.2,
                self.units[x.0 as usize].leaf_count,
                self.units[x.1 as usize].leaf_count,
                max_sim,
            );
            let sy = edge_priority(
                y.2,
                self.units[y.0 as usize].leaf_count,
                self.units[y.1 as usize].leaf_count,
                max_sim,
            );
            sy.partial_cmp(&sx).unwrap_or(Ordering::Equal)
        });

        let mut assigned_spans: FxHashMap<u32, Vec<(u32, u32)>> = FxHashMap::default();
        let mut raw_clusters: Vec<(u32, Vec<(u32, f64)>)> = Vec::new();

        for (a, b, _sim) in sorted_edges {
            if is_span_assigned(&assigned_spans, &self.units[a as usize])
                || is_span_assigned(&assigned_spans, &self.units[b as usize])
            {
                continue;
            }
            let deg_a = adj.get(&a).map_or(0, Vec::len);
            let deg_b = adj.get(&b).map_or(0, Vec::len);
            let seed = if deg_a >= deg_b { a } else { b };

            let mut members: Vec<(u32, f64)> = vec![(seed, 1.0)];
            let mut local_spans: FxHashMap<u32, Vec<(u32, u32)>> = FxHashMap::default();
            record_span(&mut local_spans, &self.units[seed as usize]);

            if let Some(neighbors) = adj.get(&seed) {
                let mut sorted_n = neighbors.clone();
                sorted_n.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap_or(Ordering::Equal));
                for (nid, sim) in sorted_n {
                    if members.len() >= 12 {
                        break;
                    }
                    let nu = &self.units[nid as usize];
                    if is_span_assigned(&assigned_spans, nu) || is_span_assigned(&local_spans, nu) {
                        continue;
                    }
                    members.push((nid, sim));
                    record_span(&mut local_spans, nu);
                }
            }

            if members.len() < 2 {
                continue;
            }
            if cross_pkg {
                let pkgs: FxHashSet<u32> = members
                    .iter()
                    .map(|(uid, _)| self.units[*uid as usize].pkg_id)
                    .collect();
                if pkgs.len() < 2 {
                    continue;
                }
            }

            for (uid, _) in &members {
                record_span(&mut assigned_spans, &self.units[*uid as usize]);
            }
            raw_clusters.push((seed, members));
            if raw_clusters.len() >= max_clusters {
                break;
            }
        }

        raw_clusters
    }

    fn dedup_overlapping_units(&self, ranked: Vec<(u32, f64)>, limit: usize) -> Vec<(u32, f64)> {
        let mut kept: Vec<(u32, f64)> = Vec::with_capacity(limit.min(ranked.len()));
        let mut per_file: FxHashMap<u32, Vec<(u32, u32)>> = FxHashMap::default();

        for (uid, score) in ranked {
            let u = &self.units[uid as usize];
            let entry = per_file.entry(u.file_idx).or_default();
            if entry
                .iter()
                .any(|&(s, e)| spans_overlap(s, e, u.line_start, u.line_end))
            {
                continue;
            }
            entry.push((u.line_start, u.line_end));
            kept.push((uid, score));
            if kept.len() >= limit {
                break;
            }
        }
        kept
    }
}

struct PruneResult {
    containment: f64,
    /// Lines containing at least one leaf selected by Prune.
    matched_lines: Vec<u32>,
    /// Lines whose leaves were ALL unselected (used for `siblings` extra-code highlighting).
    extra_lines: Vec<u32>,
    /// Lines containing at least one unselected leaf (used for `drift` divergent-code highlighting).
    divergent_lines: Vec<u32>,
}

/// Aroma Algorithm 1: Multi-set greedy leaf-selection pruning.
/// Iteratively adds the leaf in candidate `leaves` that maximizes marginal IDF-weighted
/// multi-set overlap with `target_weights` (feature -> (idf, target_count)), then maps
/// selected vs. unselected leaves to 1-based line numbers.
fn greedy_prune(
    target_weights: &FxHashMap<u64, (f64, u32)>,
    target_total_weight: f64,
    leaves: &[LeafFeatures],
    line_index: &LineIndex,
) -> PruneResult {
    let mut selected = vec![false; leaves.len()];
    let mut remaining: FxHashMap<u64, u32> = target_weights
        .iter()
        .map(|(&f, &(_, count))| (f, count))
        .collect();
    let mut covered_weight = 0.0f64;

    loop {
        let mut best_idx: Option<usize> = None;
        let mut best_gain = 0.0f64;

        for (i, lf) in leaves.iter().enumerate() {
            if selected[i] {
                continue;
            }
            let mut gain = 0.0f64;
            // Track temporary decrements within this single leaf (a leaf rarely repeats a feature,
            // but keeping exact counts preserves multiset invariants).
            for &f in &lf.features {
                if remaining.get(&f).copied().unwrap_or(0) > 0
                    && let Some(&(w, _)) = target_weights.get(&f)
                {
                    gain += w;
                }
            }
            if gain > best_gain {
                best_gain = gain;
                best_idx = Some(i);
            }
        }

        match best_idx {
            Some(idx) if best_gain > 0.0 => {
                selected[idx] = true;
                for &f in &leaves[idx].features {
                    if let Some(rem) = remaining.get_mut(&f)
                        && *rem > 0
                    {
                        *rem -= 1;
                        if let Some(&(w, _)) = target_weights.get(&f) {
                            covered_weight += w;
                        }
                    }
                }
            }
            _ => break,
        }
    }

    let mut matched_set: FxHashSet<u32> = FxHashSet::default();
    let mut unselected_set: FxHashSet<u32> = FxHashSet::default();
    for (i, lf) in leaves.iter().enumerate() {
        let line = line_index.line_of(lf.span_start);
        if selected[i] {
            matched_set.insert(line);
        } else {
            unselected_set.insert(line);
        }
    }

    let mut matched_lines: Vec<u32> = matched_set.iter().copied().collect();
    matched_lines.sort_unstable();

    let mut extra_lines: Vec<u32> = unselected_set
        .iter()
        .copied()
        .filter(|l| !matched_set.contains(l))
        .collect();
    extra_lines.sort_unstable();

    let mut divergent_lines: Vec<u32> = unselected_set.into_iter().collect();
    divergent_lines.sort_unstable();

    let containment = if target_total_weight > 0.0 {
        (covered_weight / target_total_weight).clamp(0.0, 1.0)
    } else {
        0.0
    };

    PruneResult {
        containment,
        matched_lines,
        extra_lines,
        divergent_lines,
    }
}

fn sibling_rank_score(hit: &SiblingHit) -> f64 {
    let base = hit.containment * 0.85 + hit.jaccard * 0.15;
    match hit.fix_present {
        // Boost likely-unfixed siblings when reviewing a bug fix diff.
        Some(fp) => base * (1.15 - 0.30 * fp),
        None => base,
    }
}

fn edge_priority(sim: f64, leaves_a: u32, leaves_b: u32, max_sim: f64) -> f64 {
    let size_factor = ((leaves_a.min(leaves_b) as f64).ln()).max(1.0);
    if max_sim < 0.995 {
        // Drift mode: gently reward meaningful divergence around ~0.78–0.92 while still favoring high similarity.
        let drift_bonus = 1.0 + (1.0 - sim).min(0.20);
        sim * drift_bonus * size_factor
    } else {
        sim * size_factor
    }
}

fn weighted_intersection(a: &[u64], b: &[u64], index: &CorpusIndex) -> f64 {
    let (mut i, mut j) = (0, 0);
    let mut sum = 0.0;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                sum += index.idf(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    sum
}

/// Set difference `a \ b` on sorted slices.
pub fn diff_sorted(a: &[u64], b: &[u64]) -> Vec<u64> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out
}

fn spans_overlap(s1: u32, e1: u32, s2: u32, e2: u32) -> bool {
    s1 <= e2 && s2 <= e1
}

fn is_excluded(rel_path: &str, line_start: u32, line_end: u32, excludes: &[ExcludeSpan]) -> bool {
    excludes
        .iter()
        .any(|ex| ex.rel_path == rel_path && spans_overlap(line_start, line_end, ex.line_start, ex.line_end))
}

fn is_span_assigned(map: &FxHashMap<u32, Vec<(u32, u32)>>, u: &IndexedUnit) -> bool {
    map.get(&u.file_idx)
        .is_some_and(|spans| spans.iter().any(|&(s, e)| spans_overlap(s, e, u.line_start, u.line_end)))
}

fn record_span(map: &mut FxHashMap<u32, Vec<(u32, u32)>>, u: &IndexedUnit) {
    map.entry(u.file_idx)
        .or_default()
        .push((u.line_start, u.line_end));
}
