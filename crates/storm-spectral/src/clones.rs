use crate::math::{dot, fnv1a_64, l2_norm, normalize_l2, round4, splitmix64};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Hard ceiling on pairwise cosine comparisons to bound worst-case CPU work.
const MAX_CLONE_COMPARISONS: usize = 250_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticClonePair {
    pub file_a: String,
    pub file_b: String,
    pub cosine_similarity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticCloneReport {
    pub projection_dim: usize,
    pub files_analyzed: usize,
    pub threshold: f64,
    pub clone_pairs: Vec<SemanticClonePair>,
    pub comparisons_evaluated: usize,
    pub truncated: bool,
}

pub fn detect_jl_semantic_clones(
    documents: &[(String, String)],
    projection_dim: usize,
    threshold: f64,
    max_pairs: usize,
) -> SemanticCloneReport {
    let dim = projection_dim.clamp(16, 256);
    let n = documents.len();
    if n < 2 {
        return SemanticCloneReport {
            projection_dim: dim,
            files_analyzed: n,
            threshold,
            clone_pairs: Vec::new(),
            comparisons_evaluated: 0,
            truncated: false,
        };
    }

    let mut doc_tfs: Vec<HashMap<String, f64>> = Vec::with_capacity(n);
    let mut df: HashMap<String, usize> = HashMap::new();

    for (_, content) in documents {
        let mut tf: HashMap<String, f64> = HashMap::new();
        for tok in tokenize_code(content) {
            *tf.entry(tok).or_insert(0.0) += 1.0;
        }
        for tok in tf.keys() {
            *df.entry(tok.clone()).or_insert(0) += 1;
        }
        doc_tfs.push(tf);
    }

    let scale = 1.0 / (dim as f64).sqrt();
    let n_f = n as f64;
    let mut sketches: Vec<Vec<f64>> = Vec::with_capacity(n);

    for tf in &doc_tfs {
        let mut vec_d = vec![0.0; dim];
        for (tok, &count) in tf {
            let doc_freq = *df.get(tok).unwrap_or(&1) as f64;
            let idf = ((n_f + 1.0) / (doc_freq + 1.0)).ln() + 1.0;
            let weight = (1.0 + count.ln()) * idf * scale;
            let base_hash = fnv1a_64(tok.as_bytes());
            for (j, slot) in vec_d.iter_mut().enumerate() {
                let bit =
                    splitmix64(base_hash ^ (j as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) & 1;
                if bit == 0 {
                    *slot += weight;
                } else {
                    *slot -= weight;
                }
            }
        }
        normalize_l2(&mut vec_d);
        sketches.push(vec_d);
    }

    let non_zero: Vec<bool> = sketches.iter().map(|s| l2_norm(s) >= 1e-9).collect();

    let mut pairs = Vec::new();
    let mut comparisons_evaluated = 0usize;
    let mut truncated = false;
    'outer: for i in 0..n {
        if !non_zero[i] {
            continue;
        }
        for j in (i + 1)..n {
            if !non_zero[j] {
                continue;
            }
            if comparisons_evaluated >= MAX_CLONE_COMPARISONS {
                truncated = true;
                break 'outer;
            }
            comparisons_evaluated += 1;
            let sim = dot(&sketches[i], &sketches[j]).clamp(-1.0, 1.0);
            if sim >= threshold {
                pairs.push(SemanticClonePair {
                    file_a: documents[i].0.clone(),
                    file_b: documents[j].0.clone(),
                    cosine_similarity: round4(sim),
                });
            }
        }
    }

    pairs.sort_by(|a, b| {
        b.cosine_similarity
            .partial_cmp(&a.cosine_similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    pairs.truncate(max_pairs);

    SemanticCloneReport {
        projection_dim: dim,
        files_analyzed: n,
        threshold,
        clone_pairs: pairs,
        comparisons_evaluated,
        truncated,
    }
}

fn tokenize_code(src: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in src.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if cur.len() >= 3 {
            tokens.push(std::mem::take(&mut cur));
        } else {
            cur.clear();
        }
    }
    if cur.len() >= 3 {
        tokens.push(cur);
    }
    tokens
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_pairwise_work_at_the_comparison_budget() {
        let documents: Vec<(String, String)> = (0..710)
            .map(|index| (format!("file_{index}.rs"), "fn shared_symbol() {}".to_string()))
            .collect();
        let report = detect_jl_semantic_clones(&documents, 16, 2.0, 10);

        assert_eq!(report.comparisons_evaluated, MAX_CLONE_COMPARISONS);
        assert!(report.truncated);
        assert!(report.clone_pairs.is_empty());
    }
}
