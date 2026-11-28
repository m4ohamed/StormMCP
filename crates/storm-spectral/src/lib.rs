use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct CodeGraph {
    pub nodes: Vec<String>,
    pub out_edges: Vec<Vec<usize>>,
    pub in_edges: Vec<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedNode {
    pub file: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitsNode {
    pub file: String,
    pub hub_score: f64,
    pub authority_score: f64,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpectralPartition {
    pub algebraic_connectivity_lambda2: f64,
    pub modularity_verdict: String,
    pub cluster_a: Vec<String>,
    pub cluster_b: Vec<String>,
    pub bridge_candidates: Vec<RankedNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpectralAuditReport {
    pub node_count: usize,
    pub edge_count: usize,
    pub spectral_radius: f64,
    pub shannon_coupling_entropy: f64,
    pub heuristic_coupling_index: f64,
    pub top_pagerank_pillars: Vec<RankedNode>,
    pub hits_roles: Vec<HitsNode>,
    pub god_file_anomalies: Vec<HitsNode>,
    pub fiedler_partition: SpectralPartition,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KatzRiskReport {
    pub spectral_radius: f64,
    pub attenuation_beta: f64,
    pub iterations: usize,
    pub highest_blast_risk_files: Vec<RankedNode>,
}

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
}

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
    pub fn from_adjacency(adj: &HashMap<String, Vec<String>>) -> Self {
        let mut node_set: HashSet<String> = HashSet::new();
        for (src, targets) in adj {
            node_set.insert(src.clone());
            for t in targets {
                node_set.insert(t.clone());
            }
        }
        let mut nodes: Vec<String> = node_set.into_iter().collect();
        nodes.sort();

        let idx_map: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();

        let n = nodes.len();
        let mut out_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_edges: Vec<Vec<usize>> = vec![Vec::new(); n];

        for (src, targets) in adj {
            if let Some(&u) = idx_map.get(src.as_str()) {
                let mut seen: HashSet<usize> = HashSet::new();
                for t in targets {
                    if let Some(&v) = idx_map.get(t.as_str()) {
                        if u != v && seen.insert(v) {
                            out_edges[u].push(v);
                            in_edges[v].push(u);
                        }
                    }
                }
            }
        }

        Self {
            nodes,
            out_edges,
            in_edges,
        }
    }

    pub fn edge_count(&self) -> usize {
        self.out_edges.iter().map(|e| e.len()).sum()
    }

    pub fn pagerank(&self, damping: f64, max_iters: usize, tol: f64) -> Vec<f64> {
        self.personalized_pagerank(None, damping, max_iters, tol)
    }

    pub fn personalized_pagerank(
        &self,
        seed_idx: Option<usize>,
        damping: f64,
        max_iters: usize,
        tol: f64,
    ) -> Vec<f64> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let inv_n = 1.0 / (n as f64);
        let mut teleport = vec![0.0; n];
        match seed_idx {
            Some(s) if s < n => teleport[s] = 1.0,
            _ => {
                for x in teleport.iter_mut() {
                    *x = inv_n;
                }
            }
        }

        let mut r = teleport.clone();
        let mut next = vec![0.0; n];

        let walk_adj: Vec<Vec<usize>> = if seed_idx.is_some() {
            (0..n)
                .map(|u| {
                    let mut set: HashSet<usize> = HashSet::new();
                    for &v in &self.out_edges[u] {
                        set.insert(v);
                    }
                    for &v in &self.in_edges[u] {
                        set.insert(v);
                    }
                    set.into_iter().collect()
                })
                .collect()
        } else {
            self.out_edges.clone()
        };

        for _ in 0..max_iters {
            let mut dangling_sum = 0.0;
            for (u, nbrs) in walk_adj.iter().enumerate() {
                if nbrs.is_empty() {
                    dangling_sum += r[u];
                }
            }

            for i in 0..n {
                next[i] = (1.0 - damping) * teleport[i] + damping * dangling_sum * teleport[i];
            }

            for (u, nbrs) in walk_adj.iter().enumerate() {
                if !nbrs.is_empty() {
                    let share = damping * r[u] / (nbrs.len() as f64);
                    for &v in nbrs {
                        next[v] += share;
                    }
                }
            }

            let l1_diff: f64 = next
                .iter()
                .zip(r.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();
            r.copy_from_slice(&next);
            if l1_diff < tol {
                break;
            }
        }

        let total: f64 = r.iter().sum();
        if total > 0.0 {
            for val in r.iter_mut() {
                *val /= total;
            }
        }
        r
    }

    pub fn pack_context(
        &self,
        seed_file: &str,
        items: &HashMap<String, ContextItemInput>,
        budget_tokens: usize,
    ) -> ContextPackReport {
        self.pack_context_multi_seed(&[seed_file.to_string()], items, budget_tokens)
    }

    pub fn personalized_pagerank_multi(
        &self,
        seed_indices: &[usize],
        damping: f64,
        max_iters: usize,
        tol: f64,
    ) -> Vec<f64> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let valid_seeds: Vec<usize> = seed_indices.iter().copied().filter(|&i| i < n).collect();
        if valid_seeds.is_empty() {
            return self.pagerank(damping, max_iters, tol);
        }

        let mut teleport = vec![0.0; n];
        let w = 1.0 / (valid_seeds.len() as f64);
        for s in valid_seeds {
            teleport[s] += w;
        }

        let mut r = teleport.clone();
        let mut next = vec![0.0; n];
        let walk_adj: Vec<Vec<usize>> = (0..n)
            .map(|u| {
                let mut set: HashSet<usize> = HashSet::new();
                for &v in &self.out_edges[u] {
                    set.insert(v);
                }
                for &v in &self.in_edges[u] {
                    set.insert(v);
                }
                set.into_iter().collect()
            })
            .collect();

        for _ in 0..max_iters {
            let mut dangling_sum = 0.0;
            for (u, nbrs) in walk_adj.iter().enumerate() {
                if nbrs.is_empty() {
                    dangling_sum += r[u];
                }
            }
            for i in 0..n {
                next[i] = (1.0 - damping) * teleport[i] + damping * dangling_sum * teleport[i];
            }
            for (u, nbrs) in walk_adj.iter().enumerate() {
                if !nbrs.is_empty() {
                    let share = damping * r[u] / (nbrs.len() as f64);
                    for &v in nbrs {
                        next[v] += share;
                    }
                }
            }
            let l1_diff: f64 = next
                .iter()
                .zip(r.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();
            r.copy_from_slice(&next);
            if l1_diff < tol {
                break;
            }
        }
        let total: f64 = r.iter().sum();
        if total > 0.0 {
            for val in r.iter_mut() {
                *val /= total;
            }
        }
        r
    }

    pub fn pack_context_multi_seed(
        &self,
        seed_files: &[String],
        items: &HashMap<String, ContextItemInput>,
        budget_tokens: usize,
    ) -> ContextPackReport {
        let seed_set: HashSet<&str> = seed_files.iter().map(|s| s.as_str()).collect();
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

        for sf in seed_files {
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

        ContextPackReport {
            seed_file: seed_files.join(", "),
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
            let raw = if full { item.full_content.clone() } else { sigs_of(item) };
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
        let idx_of: HashMap<&str, usize> =
            self.nodes.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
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
        // most seed links first; ties by smaller signature size, then name for determinism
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

    pub fn hits(&self, max_iters: usize, tol: f64) -> (Vec<f64>, Vec<f64>) {
        let n = self.nodes.len();
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        let init = 1.0 / (n as f64).sqrt();
        let mut hubs = vec![init; n];
        let mut auths = vec![init; n];

        for _ in 0..max_iters {
            let mut new_auths = vec![0.0; n];
            for (v, ins) in self.in_edges.iter().enumerate() {
                new_auths[v] = ins.iter().map(|&u| hubs[u]).sum();
            }
            normalize_l2(&mut new_auths);

            let mut new_hubs = vec![0.0; n];
            for (u, outs) in self.out_edges.iter().enumerate() {
                new_hubs[u] = outs.iter().map(|&v| new_auths[v]).sum();
            }
            normalize_l2(&mut new_hubs);

            let diff = l2_distance(&hubs, &new_hubs) + l2_distance(&auths, &new_auths);
            hubs = new_hubs;
            auths = new_auths;
            if diff < tol {
                break;
            }
        }

        (hubs, auths)
    }

    pub fn estimate_spectral_radius(&self, max_iters: usize) -> f64 {
        let n = self.nodes.len();
        if n == 0 || self.edge_count() == 0 {
            return 0.0;
        }
        let mut v = vec![1.0 / (n as f64).sqrt(); n];
        let mut lambda = 0.0;

        for _ in 0..max_iters {
            let mut av = vec![0.0; n];
            for (u, outs) in self.out_edges.iter().enumerate() {
                for &w in outs {
                    av[u] += v[w];
                }
            }
            let norm = l2_norm(&av);
            if norm < 1e-12 {
                return 0.0;
            }
            let next_lambda = dot(&v, &av);
            for x in av.iter_mut() {
                *x /= norm;
            }
            if (next_lambda - lambda).abs() < 1e-8 {
                return norm;
            }
            lambda = next_lambda;
            v = av;
        }
        lambda.abs()
    }

    pub fn katz_centrality(&self, max_iters: usize, tol: f64) -> KatzRiskReport {
        let n = self.nodes.len();
        let rho = self.estimate_spectral_radius(80);
        let beta = 0.85 / rho.max(1.0);

        if n == 0 {
            return KatzRiskReport {
                spectral_radius: 0.0,
                attenuation_beta: beta,
                iterations: 0,
                highest_blast_risk_files: Vec::new(),
            };
        }

        let mut c = vec![0.0; n];
        let mut next = vec![0.0; n];
        let mut iters = 0;

        for it in 1..=max_iters {
            iters = it;
            for (v, ins) in self.in_edges.iter().enumerate() {
                let incoming_influence: f64 = ins.iter().map(|&u| 1.0 + c[u]).sum();
                next[v] = beta * incoming_influence;
            }
            let diff = l2_distance(&c, &next);
            c.copy_from_slice(&next);
            if diff < tol {
                break;
            }
        }

        let mut ranked: Vec<RankedNode> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, f)| RankedNode {
                file: f.clone(),
                score: round4(c[i]),
            })
            .collect();
        ranked.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(20);

        KatzRiskReport {
            spectral_radius: round4(rho),
            attenuation_beta: round4(beta),
            iterations: iters,
            highest_blast_risk_files: ranked,
        }
    }

    pub fn fiedler_spectral_partition(&self, max_iters: usize) -> SpectralPartition {
        let n = self.nodes.len();
        if n < 2 || self.edge_count() == 0 {
            return SpectralPartition {
                algebraic_connectivity_lambda2: 0.0,
                modularity_verdict: "Insufficient edges for spectral partitioning".to_string(),
                cluster_a: self.nodes.clone(),
                cluster_b: Vec::new(),
                bridge_candidates: Vec::new(),
            };
        }

        let mut sym_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for u in 0..n {
            let mut nbrs: HashSet<usize> = HashSet::new();
            for &v in &self.out_edges[u] {
                nbrs.insert(v);
            }
            for &v in &self.in_edges[u] {
                nbrs.insert(v);
            }
            let mut list: Vec<usize> = nbrs.into_iter().collect();
            list.sort_unstable();
            sym_adj[u] = list;
        }

        let deg: Vec<f64> = sym_adj.iter().map(|nbrs| nbrs.len() as f64).collect();
        let inv_sqrt_deg: Vec<f64> = deg
            .iter()
            .map(|&d| if d > 0.0 { 1.0 / d.sqrt() } else { 0.0 })
            .collect();

        let mut u0: Vec<f64> = deg.iter().map(|&d| d.sqrt()).collect();
        normalize_l2(&mut u0);

        let mut v: Vec<f64> = (0..n)
            .map(|i| {
                let h = splitmix64((i as u64).wrapping_add(0x9E37_79B9_7F4A_7C15));
                ((h as f64) / (u64::MAX as f64)) * 2.0 - 1.0
            })
            .collect();
        orthogonalize_against(&mut v, &u0);
        normalize_l2(&mut v);

        for _ in 0..max_iters {
            let mut mv = vec![0.0; n];
            for u in 0..n {
                let mut sum = v[u];
                if inv_sqrt_deg[u] > 0.0 {
                    let nbr_sum: f64 = sym_adj[u].iter().map(|&w| inv_sqrt_deg[w] * v[w]).sum();
                    sum += inv_sqrt_deg[u] * nbr_sum;
                }
                mv[u] = sum;
            }
            orthogonalize_against(&mut mv, &u0);
            let norm = l2_norm(&mv);
            if norm < 1e-12 {
                break;
            }
            for x in mv.iter_mut() {
                *x /= norm;
            }
            let delta = l2_distance(&v, &mv);
            v = mv;
            if delta < 1e-8 {
                break;
            }
        }

        let mut lv = vec![0.0; n];
        for u in 0..n {
            let mut val = v[u];
            if inv_sqrt_deg[u] > 0.0 {
                let nbr_sum: f64 = sym_adj[u].iter().map(|&w| inv_sqrt_deg[w] * v[w]).sum();
                val -= inv_sqrt_deg[u] * nbr_sum;
            }
            lv[u] = val;
        }
        let lambda2 = dot(&v, &lv).clamp(0.0, 2.0);
        let fiedler: Vec<f64> = (0..n).map(|i| inv_sqrt_deg[i] * v[i]).collect();

        let mut cluster_a = Vec::new();
        let mut cluster_b = Vec::new();
        let mut bridge_candidates = Vec::new();

        for (i, &coord) in fiedler.iter().enumerate() {
            if coord >= 0.0 {
                cluster_a.push(self.nodes[i].clone());
            } else {
                cluster_b.push(self.nodes[i].clone());
            }
            if deg[i] >= 2.0 {
                let bridge_score = deg[i] / (1.0 + coord.abs() * 25.0);
                bridge_candidates.push(RankedNode {
                    file: self.nodes[i].clone(),
                    score: round4(bridge_score),
                });
            }
        }
        bridge_candidates
            .sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        bridge_candidates.truncate(10);

        let verdict = if lambda2 < 0.08 {
            "Highly Modular (clean separable domains)".to_string()
        } else if lambda2 < 0.30 {
            "Moderately Coupled (healthy with clear cut boundaries)".to_string()
        } else {
            "Tightly Tangled (high algebraic connectivity - refactor bridge files)".to_string()
        };

        SpectralPartition {
            algebraic_connectivity_lambda2: round4(lambda2),
            modularity_verdict: verdict,
            cluster_a,
            cluster_b,
            bridge_candidates,
        }
    }

    pub fn shannon_coupling_entropy(&self) -> f64 {
        let total_edges = self.edge_count() as f64;
        let n = self.nodes.len();
        if n <= 1 || total_edges == 0.0 {
            return 0.0;
        }
        let mut h = 0.0;
        for u in 0..n {
            let deg = (self.out_edges[u].len() + self.in_edges[u].len()) as f64;
            if deg > 0.0 {
                let p = deg / (2.0 * total_edges);
                h -= p * p.log2();
            }
        }
        let max_h = (n as f64).log2();
        if max_h > 0.0 {
            (h / max_h).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    pub fn run_full_audit(&self) -> SpectralAuditReport {
        let pr = self.pagerank(0.85, 100, 1e-9);
        let (hubs, auths) = self.hits(100, 1e-8);
        let rho = self.estimate_spectral_radius(80);
        let entropy = self.shannon_coupling_entropy();
        let partition = self.fiedler_spectral_partition(120);

        let mut pillars: Vec<RankedNode> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, f)| RankedNode {
                file: f.clone(),
                score: round4(pr[i]),
            })
            .collect();
        pillars.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        pillars.truncate(15);

        let mut hits_roles = Vec::with_capacity(self.nodes.len());
        let mut god_anomalies = Vec::new();
        for i in 0..self.nodes.len() {
            let h = hubs[i];
            let a = auths[i];
            let role = if h > 0.25 && a > 0.25 {
                "God-File Anomaly (High Hub + High Authority)"
            } else if a > h * 1.4 && a > 0.05 {
                "Core Authority (Foundational Dependency)"
            } else if h > a * 1.4 && h > 0.05 {
                "Orchestrator Hub (Coordinator)"
            } else {
                "Balanced Module"
            };
            let entry = HitsNode {
                file: self.nodes[i].clone(),
                hub_score: round4(h),
                authority_score: round4(a),
                role: role.to_string(),
            };
            if h > 0.25 && a > 0.25 {
                god_anomalies.push(entry.clone());
            }
            hits_roles.push(entry);
        }
        hits_roles.sort_by(|a, b| {
            (b.hub_score + b.authority_score)
                .partial_cmp(&(a.hub_score + a.authority_score))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits_roles.truncate(20);

        let lambda_penalty = (partition.algebraic_connectivity_lambda2 * 45.0).min(45.0);
        let god_penalty = (god_anomalies.len() as f64 * 8.0).min(25.0);
        let entropy_bonus = entropy * 15.0;
        let health =
            (100.0 - lambda_penalty - god_penalty - (15.0 - entropy_bonus)).clamp(0.0, 100.0);

        SpectralAuditReport {
            node_count: self.nodes.len(),
            edge_count: self.edge_count(),
            spectral_radius: round4(rho),
            shannon_coupling_entropy: round4(entropy),
            heuristic_coupling_index: round4(health),
            top_pagerank_pillars: pillars,
            hits_roles,
            god_file_anomalies: god_anomalies,
            fiedler_partition: partition,
        }
    }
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
            for j in 0..dim {
                let bit =
                    splitmix64(base_hash ^ (j as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) & 1;
                if bit == 0 {
                    vec_d[j] += weight;
                } else {
                    vec_d[j] -= weight;
                }
            }
        }
        normalize_l2(&mut vec_d);
        sketches.push(vec_d);
    }

    let mut pairs = Vec::new();
    for i in 0..n {
        if l2_norm(&sketches[i]) < 1e-9 {
            continue;
        }
        for j in (i + 1)..n {
            if l2_norm(&sketches[j]) < 1e-9 {
                continue;
            }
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
    (text.len() + 3) / 4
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

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn l2_norm(v: &[f64]) -> f64 {
    dot(v, v).sqrt()
}

fn normalize_l2(v: &mut [f64]) {
    let n = l2_norm(v);
    if n > 1e-12 {
        for x in v.iter_mut() {
            *x /= n;
        }
    }
}

fn l2_distance(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x - y) * (x - y))
        .sum::<f64>()
        .sqrt()
}

fn orthogonalize_against(v: &mut [f64], basis: &[f64]) {
    let proj = dot(v, basis);
    for (x, &b) in v.iter_mut().zip(basis.iter()) {
        *x -= proj * b;
    }
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_context_respects_token_budget_strictly() {
        let mut adj = HashMap::new();
        adj.insert("src/auth.rs".into(), vec!["src/db.rs".into()]);
        adj.insert("src/api.rs".into(), vec!["src/auth.rs".into()]);

        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        items.insert(
            "src/auth.rs".into(),
            ContextItemInput {
                file: "src/auth.rs".into(),
                full_content: "x".repeat(2000),
                compact_signatures: "s".repeat(1000),
            },
        );
        let pack = g.pack_context("src/auth.rs", &items, 50);
        assert!(pack.used_tokens <= 50);
        assert!(estimate_tokens(&pack.slices[0].content) <= 50);
    }

    #[test]
    fn hop1_truncates_oversized_seed_instead_of_dropping_it() {
        let mut adj = HashMap::new();
        adj.insert("src/lib.rs".into(), vec!["src/big.rs".into()]);
        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        items.insert(
            "src/lib.rs".into(),
            ContextItemInput {
                file: "src/lib.rs".into(),
                full_content: "a".repeat(400),
                compact_signatures: "a".repeat(400),
            },
        );
        items.insert(
            "src/big.rs".into(),
            ContextItemInput {
                file: "src/big.rs".into(),
                full_content: "b".repeat(400_000),
                compact_signatures: "b".repeat(400_000),
            },
        );
        let seeds = vec!["src/lib.rs".to_string(), "src/big.rs".to_string()];
        let pack = g.pack_context_hop1(&seeds, &items, 200, 0, true);
        assert!(pack.used_tokens <= 200);
        let big = pack
            .slices
            .iter()
            .find(|s| s.file == "src/big.rs")
            .expect("oversized seed must be truncated, not dropped");
        assert!(!big.content.trim().is_empty());
        assert!(estimate_tokens(&big.content) <= 100);
    }

    #[test]
    fn hop1_oversized_seed_does_not_starve_later_seeds() {
        let mut adj = HashMap::new();
        adj.insert("src/lib.rs".into(), vec!["src/big.rs".into()]);
        adj.insert("src/big.rs".into(), vec!["src/small.rs".into()]);
        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        for (f, fill) in [
            ("src/lib.rs", "a"),
            ("src/big.rs", "b"),
            ("src/small.rs", "c"),
        ] {
            let len = if f == "src/big.rs" { 400_000 } else { 400 };
            items.insert(
                f.into(),
                ContextItemInput {
                    file: f.into(),
                    full_content: fill.repeat(len),
                    compact_signatures: fill.repeat(len),
                },
            );
        }
        let seeds = vec![
            "src/lib.rs".to_string(),
            "src/big.rs".to_string(),
            "src/small.rs".to_string(),
        ];
        let pack = g.pack_context_hop1(&seeds, &items, 300, 0, true);
        assert!(pack.used_tokens <= 300);
        let files: Vec<&str> = pack.slices.iter().map(|s| s.file.as_str()).collect();
        assert!(files.contains(&"src/lib.rs"), "{files:?}");
        assert!(files.contains(&"src/small.rs"), "{files:?}");
        assert!(files.contains(&"src/big.rs"), "{files:?}");
    }

    #[test]
    fn hop1_multiple_oversized_seeds_split_remaining_budget_fairly() {
        let mut adj = HashMap::new();
        adj.insert("src/lib.rs".into(), vec!["src/big1.rs".into(), "src/big2.rs".into()]);
        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        items.insert(
            "src/lib.rs".into(),
            ContextItemInput {
                file: "src/lib.rs".into(),
                full_content: "a".repeat(400),
                compact_signatures: "a".repeat(400),
            },
        );
        for (f, ch) in [("src/big1.rs", "b"), ("src/big2.rs", "c")] {
            items.insert(
                f.into(),
                ContextItemInput {
                    file: f.into(),
                    full_content: ch.repeat(400_000),
                    compact_signatures: ch.repeat(400_000),
                },
            );
        }
        let seeds = vec![
            "src/lib.rs".to_string(),
            "src/big1.rs".to_string(),
            "src/big2.rs".to_string(),
        ];
        let pack = g.pack_context_hop1(&seeds, &items, 300, 0, true);
        assert!(pack.used_tokens <= 300);
        let files: Vec<&str> = pack.slices.iter().map(|s| s.file.as_str()).collect();
        assert!(files.contains(&"src/lib.rs"), "{files:?}");
        assert!(files.contains(&"src/big1.rs"), "{files:?}");
        assert!(files.contains(&"src/big2.rs"), "{files:?}");
    }

    #[test]
    fn fiedler_bisects_barbell_graph() {
        let mut adj = HashMap::new();
        adj.insert("a1.rs".into(), vec!["a2.rs".into(), "a3.rs".into()]);
        adj.insert("a2.rs".into(), vec!["a1.rs".into(), "a3.rs".into()]);
        adj.insert("a3.rs".into(), vec!["a1.rs".into(), "a2.rs".into(), "b1.rs".into()]);
        adj.insert("b1.rs".into(), vec!["b2.rs".into(), "b3.rs".into()]);
        adj.insert("b2.rs".into(), vec!["b1.rs".into(), "b3.rs".into()]);
        adj.insert("b3.rs".into(), vec!["b1.rs".into(), "b2.rs".into()]);

        let g = CodeGraph::from_adjacency(&adj);
        let part = g.fiedler_spectral_partition(200);
        assert!(part.algebraic_connectivity_lambda2 > 0.0);
        assert_eq!(part.cluster_a.len(), 3);
        assert_eq!(part.cluster_b.len(), 3);
    }

    #[test]
    fn pack_context_excludes_disconnected_noise_files() {
        let mut adj = HashMap::new();
        adj.insert("src/main.rs".into(), vec!["src/auth.rs".into()]);
        adj.insert("src/auth.rs".into(), vec![]);
        adj.insert("src/unrelated_noise.rs".into(), vec![]);

        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        for (f, body) in [
            ("src/main.rs", "fn main() {}"),
            ("src/auth.rs", "pub fn login() {}"),
            ("src/unrelated_noise.rs", "pub fn noise() {}"),
        ] {
            items.insert(
                f.to_string(),
                ContextItemInput {
                    file: f.to_string(),
                    full_content: body.to_string(),
                    compact_signatures: body.to_string(),
                },
            );
        }
        let pack = g.pack_context("src/main.rs", &items, 4000);
        let packed: Vec<&str> = pack.slices.iter().map(|s| s.file.as_str()).collect();
        assert!(packed.contains(&"src/main.rs"));
        assert!(packed.contains(&"src/auth.rs"));
        assert!(!packed.contains(&"src/unrelated_noise.rs"));
    }
}
