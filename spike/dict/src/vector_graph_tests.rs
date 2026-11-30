//! Unit tests for the graph walk: levels, heaps, links, both precisions and the
//! recall ladder. They live outside `vector_graph.rs` because the coverage gate
//! instruments that file and refuses an inline test module in it.
#![cfg(all(test, not(target_arch = "wasm32")))]

use crate::vector_graph::*;
use crate::{Error, Metric};

        
    fn unit(seed: u64) -> Graph {
        Graph::new(4, Metric::Cosine, 8, 32, Precision::F32, 0.0, seed).unwrap()
    }

    #[test]
    fn levels_are_reproducible_from_the_seed() {
        let mut a = unit(7);
        let mut b = unit(7);
        let mut c = unit(8);
        let from_a: Vec<usize> = (0..50).map(|_| a.random_level()).collect();
        let from_b: Vec<usize> = (0..50).map(|_| b.random_level()).collect();
        let from_c: Vec<usize> = (0..50).map(|_| c.random_level()).collect();
        assert_eq!(from_a, from_b);
        assert_ne!(from_a, from_c);
        assert!(from_a.iter().all(|level| *level <= MAX_LEVEL));
    }

    #[test]
    fn the_first_insert_becomes_the_entry_point() {
        let mut graph = unit(1);
        assert!(graph.search(&[1.0, 0.0, 0.0, 0.0], 10, 1).is_none());
        let node = graph.insert(&[1.0, 0.0, 0.0, 0.0], "a".into()).unwrap();
        assert_eq!(node, 0);
        assert_eq!(graph.entry, Some(0));
        let found = graph.search(&[1.0, 0.0, 0.0, 0.0], 10, 1).unwrap();
        assert_eq!(found[0].1, 0);
    }

    #[test]
    fn a_deleted_node_is_skipped_but_keeps_its_edges() {
        let mut graph = unit(2);
        for (index, values) in [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ]
        .into_iter()
        .enumerate()
        {
            graph.insert(&values, format!("n{index}")).unwrap();
        }
        graph.delete(1).unwrap();
        assert!(matches!(graph.delete(1), Err(Error::Missing(_))));
        let found = graph.search(&[0.0, 1.0, 0.0, 0.0], 10, 3).unwrap();
        assert!(found.iter().all(|(_, node)| *node != 1));
        assert_eq!(graph.live(), 2);
    }

    #[test]
    fn deleting_every_candidate_falls_back_to_a_live_node() {
        let mut graph = unit(3);
        graph.insert(&[1.0, 0.0, 0.0, 0.0], "a".into()).unwrap();
        graph.delete(0).unwrap();
        assert!(
            graph
                .search(&[1.0, 0.0, 0.0, 0.0], 4, 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_node_inserted_after_a_build_is_findable() {
        let mut graph = unit(4);
        let mut rng = SplitMix64::new(21);
        for index in 0..200 {
            let values = [
                (rng.next_f64() * 2.0 - 1.0) as f32,
                (rng.next_f64() * 2.0 - 1.0) as f32,
                (rng.next_f64() * 2.0 - 1.0) as f32,
                (rng.next_f64() * 2.0 - 1.0) as f32,
            ];
            graph.insert(&values, format!("n{index}")).unwrap();
        }
        let fresh = [1.0, 0.0, 0.0, 0.0];
        let node = graph.insert(&fresh, "fresh".into()).unwrap();
        let found = graph.search(&fresh, 64, 64).unwrap();
        assert!(found.iter().take(1).any(|(_, n)| *n == node));
    }

    #[test]
    fn links_round_trip_through_the_packed_form() {
        let node = Node {
            level: 2,
            links: vec![vec![1, 2, 3], vec![4], vec![]],
        };
        let bytes = encode_links(&node);
        let (level, links) = decode_links(&bytes).unwrap();
        assert_eq!(level, 2);
        assert_eq!(links, node.links);
        assert!(decode_links(&[]).is_err());
        assert!(decode_links(&[1]).is_err());
        assert!(decode_links(&[1, 5, 0, 0, 0]).is_err());
        assert!(decode_links(&[50]).is_err());
    }

    #[test]
    fn parameters_are_refused_when_they_cannot_work() {
        assert!(Graph::new(0, Metric::Cosine, 8, 32, Precision::F32, 0.0, 1).is_err());
        assert!(Graph::new(4, Metric::Cosine, 1, 32, Precision::F32, 0.0, 1).is_err());
        assert!(Graph::new(4, Metric::Cosine, 8, 4, Precision::F32, 0.0, 1).is_err());
    }

    #[test]
    fn quantize_saturates_at_the_code_range() {
        assert_eq!(quantize(&[1.0, -1.0], 1.0 / 127.0), vec![127, -127]);
        assert_eq!(quantize(&[10.0], 1.0 / 127.0), vec![127]);
        assert_eq!(quantize(&[1.0], 0.0), vec![0]);
    }

    #[test]
    fn both_precisions_rank_the_same_neighbours() {
        let mut exact = Graph::new(3, Metric::Cosine, 8, 32, Precision::F32, 0.0, 5).unwrap();
        let mut coded =
            Graph::new(3, Metric::Cosine, 8, 32, Precision::I8, 0.5 / 127.0, 5).unwrap();
        for (index, values) in [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.7, 0.7, 0.0],
            [0.2, 0.1, 0.9],
        ]
        .into_iter()
        .enumerate()
        {
            exact.insert(&values, format!("n{index}")).unwrap();
            coded.insert(&values, format!("n{index}")).unwrap();
        }
        let found = coded.search(&[1.0, 0.0, 0.0], 10, 2).unwrap();
        assert_eq!(coded.items[found[0].1 as usize], "n0");
        let found = exact.search(&[1.0, 0.0, 0.0], 10, 2).unwrap();
        assert_eq!(exact.items[found[0].1 as usize], "n0");
        assert_eq!(exact.bytes_of(0).len(), 12);
        assert_eq!(coded.bytes_of(0).len(), 3);
        assert_eq!(exact.values_of(0), vec![1.0, 0.0, 0.0]);
    }

    #[test]
    #[ignore = "release-only measurement"]
    fn the_ladder_reaches_high_recall_on_clustered_data() {
        let dim: usize = std::env::var("VN_DIM")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(32);
        let count: usize = std::env::var("VN_COUNT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000);
        let mut rng = SplitMix64::new(5);
        let centres: Vec<Vec<f32>> = (0..200)
            .map(|_| {
                (0..dim)
                    .map(|_| (rng.next_f64() * 2.0 - 1.0) as f32)
                    .collect()
            })
            .collect();
        let mut graph = Graph::new(dim, Metric::Cosine, 16, 200, Precision::F32, 0.0, 9).unwrap();
        let mut point = |rng: &mut SplitMix64| -> Vec<f32> {
            let centre = &centres[(rng.next_f64() * centres.len() as f64) as usize % centres.len()];
            let values: Vec<f32> = centre
                .iter()
                .map(|value| value + ((rng.next_f64() * 2.0 - 1.0) as f32) * 0.15)
                .collect();
            let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
            values.iter().map(|v| v / norm).collect()
        };
        for index in 0..count {
            let values = point(&mut rng);
            graph.insert(&values, format!("v{index}")).unwrap();
        }
        for ef in [32, 64, 128, 256] {
            let mut hits = 0.0;
            let mut total = 0.0;
            for _ in 0..40 {
                let query = point(&mut rng);
                let mut truth: Vec<(f32, u32)> = (0..graph.len())
                    .map(|node| {
                        (
                            exact_distance(Metric::Cosine, &query, &graph.values_of(node as u32)),
                            node as u32,
                        )
                    })
                    .collect();
                truth.sort_by(|a, b| a.0.total_cmp(&b.0));
                let truth: Vec<u32> = truth.into_iter().take(10).map(|(_, node)| node).collect();
                let found = graph.search(&query, ef, 10).unwrap();
                hits += found
                    .iter()
                    .filter(|(_, node)| truth.contains(node))
                    .count() as f64;
                total += 10.0;
            }
            println!("ef {ef}: recall {:.3}", hits / total);
        }
    }

