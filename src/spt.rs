use rustc_hash::FxHashMap;

#[inline]
fn hash_u64_step(mut h: u64, val: u64) -> u64 {
    for b in val.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
fn hash_str_step(mut h: u64, s: &str) -> u64 {
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= 0xff;
    h.wrapping_mul(0x100000001b3)
}

/// Ancestor frame kept on the builder stack while walking the AST.
#[derive(Debug, Clone)]
pub struct AncestorFrame {
    pub label: &'static str,
    pub child_idx: u16,
    /// If this ancestor is a static member expression `obj.prop`, stores `prop`
    /// so Aroma's variable-usage context for `obj` uses the property name (Section 3.1).
    pub member_prop: Option<String>,
}

/// A non-keyword leaf token in Aroma's Simplified Parse Tree.
#[derive(Debug, Clone)]
pub struct SptLeaf {
    /// Normalized token text (`#VAR` for local variables, `#STR` for long strings,
    /// verbatim for APIs / methods / properties / short literals).
    pub token: String,
    /// Exact byte span in the source file.
    pub span_start: u32,
    pub span_end: u32,
    /// Local symbol ID if this leaf is a local variable binding or reference.
    pub local_sym: Option<u32>,
    /// Up to 3 ancestor frames: (child_idx, ancestor_label) from nearest parent upward.
    pub parents: [(u16, &'static str); 3],
    pub parent_len: u8,
    /// Aroma usage context C(n) for local variables (e.g. `prop:foo` or `1:#=#`).
    pub var_context: String,
}

/// Extracted Aroma feature representation for a unit (function/method/block).
#[derive(Debug, Clone)]
pub struct LeafFeatures {
    pub span_start: u32,
    pub span_end: u32,
    pub features: Vec<u64>,
}

/// Emit all four Aroma feature families for each leaf in source order via `emit(leaf_idx, hash)`.
fn for_each_leaf_feature(leaves: &[SptLeaf], mut emit: impl FnMut(usize, u64)) {
    let mut last_use_for_sym: FxHashMap<u32, usize> = FxHashMap::default();
    let mut prev_use: Vec<Option<usize>> = vec![None; leaves.len()];
    let mut next_use: Vec<Option<usize>> = vec![None; leaves.len()];

    for (i, leaf) in leaves.iter().enumerate() {
        if let Some(sym) = leaf.local_sym
            && let Some(prev_idx) = last_use_for_sym.insert(sym, i)
        {
            prev_use[i] = Some(prev_idx);
            next_use[prev_idx] = Some(i);
        }
    }

    for (i, leaf) in leaves.iter().enumerate() {
        // (1) Token feature: Tok(tok)
        emit(i, hash_str_step(0xcbf29ce484222325 ^ 0x01, &leaf.token));

        // (2) Parent features up to depth 3: Parent(tok, child_idx, ancestor_label)
        // Intentionally omits exact depth (1/2/3) per Aroma Section 3.2 so minor nesting
        // variations still match.
        for p_i in 0..(leaf.parent_len as usize) {
            let (child_idx, label) = leaf.parents[p_i];
            let mut h = 0xcbf29ce484222325 ^ 0x02;
            h = hash_str_step(h, &leaf.token);
            h = hash_u64_step(h, child_idx as u64);
            h = hash_str_step(h, label);
            emit(i, h);
        }

        // (3) Sibling features: Sib(prev_tok, tok) and Sib(tok, next_tok)
        if i > 0 {
            let mut h = 0xcbf29ce484222325 ^ 0x03;
            h = hash_str_step(h, &leaves[i - 1].token);
            h = hash_str_step(h, &leaf.token);
            emit(i, h);
        }
        if i + 1 < leaves.len() {
            let mut h = 0xcbf29ce484222325 ^ 0x03;
            h = hash_str_step(h, &leaf.token);
            h = hash_str_step(h, &leaves[i + 1].token);
            emit(i, h);
        }

        // (4) Variable usage features: VarUse(C(PrevUse(n)), C(n)) and VarUse(C(n), C(NextUse(n)))
        if leaf.local_sym.is_some() {
            if let Some(pi) = prev_use[i] {
                let mut h = 0xcbf29ce484222325 ^ 0x04;
                h = hash_str_step(h, &leaves[pi].var_context);
                h = hash_str_step(h, &leaf.var_context);
                emit(i, h);
            }
            if let Some(ni) = next_use[i] {
                let mut h = 0xcbf29ce484222325 ^ 0x04;
                h = hash_str_step(h, &leaf.var_context);
                h = hash_str_step(h, &leaves[ni].var_context);
                emit(i, h);
            }
        }
    }
}

/// Compute per-leaf features, deduplicated sorted feature set, and feature multiplicity counts.
pub fn featurize_leaves_with_counts(
    leaves: &[SptLeaf],
) -> (Vec<LeafFeatures>, Vec<u64>, FxHashMap<u64, u32>) {
    let mut per_leaf: Vec<LeafFeatures> = leaves
        .iter()
        .map(|l| LeafFeatures {
            span_start: l.span_start,
            span_end: l.span_end,
            features: Vec::with_capacity(9),
        })
        .collect();
    let mut all_features: Vec<u64> = Vec::with_capacity(leaves.len() * 7);
    let mut counts: FxHashMap<u64, u32> = FxHashMap::default();

    for_each_leaf_feature(leaves, |i, h| {
        per_leaf[i].features.push(h);
        all_features.push(h);
        *counts.entry(h).or_insert(0) += 1;
    });

    all_features.sort_unstable();
    all_features.dedup();
    (per_leaf, all_features, counts)
}

/// Compute only the unique sorted feature vector without allocating per-leaf storage.
/// Used during Phase I full-repo indexing to minimize memory footprint.
pub fn featurize_leaves_compact(leaves: &[SptLeaf]) -> Vec<u64> {
    let mut all_features: Vec<u64> = Vec::with_capacity(leaves.len() * 7);
    for_each_leaf_feature(leaves, |_, h| all_features.push(h));
    all_features.sort_unstable();
    all_features.dedup();
    all_features
}
