use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct CodeGraph {
    pub nodes: Vec<String>,
    pub out_edges: Vec<Vec<usize>>,
    pub in_edges: Vec<Vec<usize>>,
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

        let walk_adj: Vec<Vec<usize>> = if matches!(seed_idx, Some(s) if s < n) {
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
}
