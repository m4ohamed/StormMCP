use crate::graph::CodeGraph;
use crate::math::{
    dot, l2_distance, l2_norm, normalize_l2, orthogonalize_against, round4, splitmix64,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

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

impl CodeGraph {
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
        let raw_rho = self.estimate_spectral_radius(80);
        let rho = if raw_rho.is_finite() { raw_rho } else { 0.0 };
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
            if next.iter().any(|x| !x.is_finite()) {
                break;
            }
            let diff = l2_distance(&c, &next);
            if !diff.is_finite() {
                break;
            }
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
                score: if c[i].is_finite() { round4(c[i]) } else { 0.0 },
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
