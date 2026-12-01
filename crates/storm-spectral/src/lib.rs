mod clones;
mod graph;
mod math;
mod packer;
mod spectral;

pub use clones::{detect_jl_semantic_clones, SemanticClonePair, SemanticCloneReport};
pub use graph::CodeGraph;
pub use packer::{
    estimate_tokens, truncate_to_token_budget, ContextItemInput, ContextPackReport,
    PackedContextSlice,
};
pub use spectral::{
    HitsNode, KatzRiskReport, RankedNode, SpectralAuditReport, SpectralPartition,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
        adj.insert(
            "src/lib.rs".into(),
            vec!["src/big1.rs".into(), "src/big2.rs".into()],
        );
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
        adj.insert(
            "a3.rs".into(),
            vec!["a1.rs".into(), "a2.rs".into(), "b1.rs".into()],
        );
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

    #[test]
    fn pack_context_multi_seed_deduplicates_repeated_seeds() {
        let mut adj = HashMap::new();
        adj.insert("src/a.rs".into(), vec!["src/b.rs".into()]);
        adj.insert("src/b.rs".into(), vec![]);

        let g = CodeGraph::from_adjacency(&adj);
        let mut items = HashMap::new();
        items.insert(
            "src/a.rs".into(),
            ContextItemInput {
                file: "src/a.rs".into(),
                full_content: "pub fn a() {}".into(),
                compact_signatures: "pub fn a()".into(),
            },
        );
        items.insert(
            "src/b.rs".into(),
            ContextItemInput {
                file: "src/b.rs".into(),
                full_content: "pub fn b() {}".into(),
                compact_signatures: "pub fn b()".into(),
            },
        );
        let dup_seeds = vec!["src/a.rs".to_string(), "src/a.rs".to_string()];
        let pack = g.pack_context_multi_seed(&dup_seeds, &items, 4000);
        let a_count = pack.slices.iter().filter(|s| s.file == "src/a.rs").count();
        assert_eq!(a_count, 1, "duplicate seeds must not be packed twice");
        assert_eq!(pack.seed_file, "src/a.rs");
    }

    #[test]
    fn personalized_pagerank_out_of_bounds_seed_matches_global_pagerank() {
        let mut adj = HashMap::new();
        adj.insert("a.rs".into(), vec!["b.rs".into()]);
        adj.insert("b.rs".into(), vec!["c.rs".into()]);
        adj.insert("c.rs".into(), vec![]);

        let g = CodeGraph::from_adjacency(&adj);
        let global = g.pagerank(0.85, 100, 1e-9);
        let oob = g.personalized_pagerank(Some(999), 0.85, 100, 1e-9);
        assert_eq!(global.len(), oob.len());
        for (a, b) in global.iter().zip(oob.iter()) {
            assert!((a - b).abs() < 1e-9, "global={global:?} oob={oob:?}");
        }
    }

    #[test]
    fn katz_centrality_scores_remain_finite_and_clones_skip_empty_docs() {
        let mut adj = HashMap::new();
        adj.insert("a.rs".into(), vec!["b.rs".into()]);
        adj.insert("b.rs".into(), vec!["a.rs".into()]);
        let g = CodeGraph::from_adjacency(&adj);
        let katz = g.katz_centrality(80, 1e-7);
        assert!(katz.spectral_radius.is_finite());
        assert!(katz.attenuation_beta.is_finite());
        assert!(katz
            .highest_blast_risk_files
            .iter()
            .all(|n| n.score.is_finite()));

        let docs = vec![
            ("empty.rs".to_string(), "   ".to_string()),
            (
                "copy1.rs".to_string(),
                "pub fn compute_total(values: &[i32]) -> i32 { values.iter().sum() }".to_string(),
            ),
            (
                "copy2.rs".to_string(),
                "pub fn compute_total(values: &[i32]) -> i32 { values.iter().sum() }".to_string(),
            ),
        ];
        let clones = detect_jl_semantic_clones(&docs, 64, 0.9, 10);
        assert_eq!(clones.clone_pairs.len(), 1);
        assert_eq!(clones.clone_pairs[0].file_a, "copy1.rs");
        assert_eq!(clones.clone_pairs[0].file_b, "copy2.rs");
    }
}
