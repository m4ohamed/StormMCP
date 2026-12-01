use crate::graph::CodeGraph;
use crate::math::round4;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextItemInput {
    pub file: String,
    pub full_content: String,
    pub compact_signatures: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedContextSlice {
    pub file: String,
    pub mode: String,
    pub relevance_score: f64,
    pub estimated_tokens: usize,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackReport {
    pub seed_file: String,
    pub budget_tokens: usize,
    pub used_tokens: usize,
    pub files_included: usize,
    pub slices: Vec<PackedContextSlice>,
}

impl CodeGraph {
    pub fn pack_context(
        &self,
        seed_file: &str,
        items: &HashMap<String, ContextItemInput>,
        budget_tokens: usize,
    ) -> ContextPackReport {
        self.pack_context_multi_seed(&[seed_file.to_string()], items, budget_tokens)
    }

    pub fn pack_context_multi_seed(
        &self,
        seed_files: &[String],
        items: &HashMap<String, ContextItemInput>,
        budget_tokens: usize,
    ) -> ContextPackReport {
        let mut unique_seeds: Vec<&String> = Vec::with_capacity(seed_files.len());
        let mut seed_set: HashSet<&str> = HashSet::with_capacity(seed_files.len());
        for sf in seed_files {
            if seed_set.insert(sf.as_str()) {
                unique_seeds.push(sf);
            }
        }
        let seed_indices: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| seed_set.contains(n.as_str()))
            .map(|(i, _)| i)
            .collect();
        let ppr = self.personalized_pagerank_multi(&seed_indices, 0.85, 80, 1e-8);

        let mut ranked: Vec<(String, f64)> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, f)| (f.clone(), ppr[i]))
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut slices = Vec::new();
        let mut used_tokens = 0usize;
        let mut included: HashSet<String> = HashSet::new();

        for &sf in &unique_seeds {
            if included.contains(sf) {
                continue;
            }
            if used_tokens >= budget_tokens {
                break;
            }
            if let Some(item) = items.get(sf) {
                let rem = budget_tokens - used_tokens;
                let full_toks = estimate_tokens(&item.full_content);
                if full_toks <= rem {
                    used_tokens += full_toks;
                    included.insert(sf.clone());
                    slices.push(PackedContextSlice {
                        file: sf.clone(),
                        mode: "full".to_string(),
                        relevance_score: 1.0,
                        estimated_tokens: full_toks,
                        content: item.full_content.clone(),
                    });
                } else {
                    let raw = if item.compact_signatures.trim().is_empty() {
                        &item.full_content
                    } else {
                        &item.compact_signatures
                    };
                    let trimmed = truncate_to_token_budget(raw, rem);
                    let toks = estimate_tokens(&trimmed);
                    used_tokens += toks;
                    included.insert(sf.clone());
                    slices.push(PackedContextSlice {
                        file: sf.clone(),
                        mode: if toks < estimate_tokens(raw) {
                            "signatures_truncated".to_string()
                        } else {
                            "signatures".to_string()
                        },
                        relevance_score: 1.0,
                        estimated_tokens: toks,
                        content: trimmed,
                    });
                }
            }
        }

        let max_neighbor_score = ranked
            .iter()
            .filter(|(f, _)| !included.contains(f))
            .map(|(_, s)| *s)
            .fold(0.0_f64, f64::max);
        let min_relevance = (max_neighbor_score * 0.15).max(1e-4);

        let mut candidates: Vec<(&ContextItemInput, f64, usize, f64)> = Vec::new();
        for (file, score) in &ranked {
            if included.contains(file) || *score < min_relevance {
                continue;
            }
            if let Some(item) = items.get(file) {
                let content = if item.compact_signatures.trim().is_empty() {
                    &item.full_content
                } else {
                    &item.compact_signatures
                };
                let toks = estimate_tokens(content).max(1);
                let density = (*score + 1e-4) / (toks as f64);
                candidates.push((item, *score, toks, density));
            }
        }
        candidates.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));

        for (item, score, toks, _) in candidates {
            if used_tokens + toks > budget_tokens {
                continue;
            }
            let use_sigs = !item.compact_signatures.trim().is_empty();
            let content = if use_sigs {
                item.compact_signatures.clone()
            } else {
                item.full_content.clone()
            };
            used_tokens += toks;
            slices.push(PackedContextSlice {
                file: item.file.clone(),
                mode: if use_sigs {
                    "signatures".to_string()
                } else {
                    "full".to_string()
                },
                relevance_score: round4(score),
                estimated_tokens: toks,
                content,
            });
        }

        let seed_label: Vec<&str> = unique_seeds.iter().map(|s| s.as_str()).collect();
        ContextPackReport {
            seed_file: seed_label.join(", "),
            budget_tokens,
            used_tokens,
            files_included: slices.len(),
            slices,
        }
    }

    /// Seeds (first full, rest signatures) followed by at most `hop_cap` direct
    /// import-edge neighbours (either direction) of the seeds, as signatures.
    pub fn pack_context_hop1(
        &self,
        seed_files: &[String],
        items: &HashMap<String, ContextItemInput>,
        budget_tokens: usize,
        hop_cap: usize,
        first_full_only: bool,
    ) -> ContextPackReport {
        let mut slices = Vec::new();
        let mut used = 0usize;
        let mut included: HashSet<String> = HashSet::new();
        let sigs_of = |it: &ContextItemInput| -> String {
            if it.compact_signatures.trim().is_empty() {
                it.full_content.clone()
            } else {
                it.compact_signatures.clone()
            }
        };
        // Push `item` as a slice. When it does not fit whole and `truncate_cap` is `Some(cap)`,
        // cut the content to `min(rem, cap)` with `truncate_to_token_budget` instead of dropping
        // the file: a partial slice still names the file, and one oversized signature must not
        // starve other deferred seeds.
        let push = |slices: &mut Vec<PackedContextSlice>,
                    used: &mut usize,
                    item: &ContextItemInput,
                    full: bool,
                    score: f64,
                    truncate_cap: Option<usize>|
         -> bool {
            let raw = if full {
                item.full_content.clone()
            } else {
                sigs_of(item)
            };
            let rem = budget_tokens.saturating_sub(*used);
            let content = if estimate_tokens(&raw).max(1) <= rem {
                raw
            } else if let Some(cap) = truncate_cap {
                let limit = rem.min(cap);
                truncate_to_token_budget(&raw, limit)
            } else {
                return false;
            };
            if content.trim().is_empty() {
                return false;
            }
            let toks = estimate_tokens(&content).max(1);
            *used += toks;
            slices.push(PackedContextSlice {
                file: item.file.clone(),
                mode: if full { "full" } else { "signatures" }.to_string(),
                relevance_score: score,
                estimated_tokens: toks,
                content,
            });
            true
        };
        // Pass 1: seeds that fit whole (first seed full, the rest as signatures).
        let mut deferred: Vec<usize> = Vec::new();
        for (i, sf) in seed_files.iter().enumerate() {
            if included.contains(sf) {
                continue;
            }
            if let Some(item) = items.get(sf) {
                let full = !first_full_only || i == 0;
                let mut ok = push(&mut slices, &mut used, item, full, 1.0, None);
                if !ok && full {
                    ok = push(&mut slices, &mut used, item, false, 1.0, None);
                }
                if ok {
                    included.insert(sf.clone());
                } else {
                    deferred.push(i);
                }
            }
        }
        // Pass 2: seeds that did not fit whole split the remaining budget fairly
        // so the first oversized seed cannot starve the rest.
        let total_deferred = deferred.len();
        for (pos, i) in deferred.into_iter().enumerate() {
            let sf = &seed_files[i];
            if included.contains(sf) {
                continue;
            }
            let rem = budget_tokens.saturating_sub(used);
            if rem == 0 {
                break;
            }
            let left = (total_deferred - pos).max(1);
            let share = (rem / left).max(1);
            if let Some(item) = items.get(sf) {
                let full = !first_full_only || i == 0;
                let mut ok = push(&mut slices, &mut used, item, full, 1.0, Some(share));
                if !ok && full {
                    ok = push(&mut slices, &mut used, item, false, 1.0, Some(share));
                }
                if ok {
                    included.insert(sf.clone());
                }
            }
        }
        let idx_of: HashMap<&str, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        let mut counts: HashMap<usize, usize> = HashMap::new();
        for sf in seed_files {
            if let Some(&u) = idx_of.get(sf.as_str()) {
                let mut seen: HashSet<usize> = HashSet::new();
                for &v in self.out_edges[u].iter().chain(self.in_edges[u].iter()) {
                    if seen.insert(v) {
                        *counts.entry(v).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut cands: Vec<(usize, usize)> = counts.into_iter().collect();
        // most seed links first; ties by name for determinism
        cands.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| self.nodes[a.0].cmp(&self.nodes[b.0]))
        });
        let mut added = 0usize;
        for (v, c) in cands {
            if added >= hop_cap {
                break;
            }
            let name = &self.nodes[v];
            if included.contains(name) {
                continue;
            }
            if let Some(item) = items.get(name) {
                if push(&mut slices, &mut used, item, false, c as f64, None) {
                    included.insert(name.clone());
                    added += 1;
                }
            }
        }
        ContextPackReport {
            seed_file: seed_files.join(", "),
            budget_tokens,
            used_tokens: used,
            files_included: slices.len(),
            slices,
        }
    }
}

pub fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    let max_bytes = max_tokens.saturating_mul(4);
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text[..cut].to_string()
}

pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}
