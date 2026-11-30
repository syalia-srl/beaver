//! The HNSW graph behind an approximate vector search: level assignment, the
//! neighbour walk, the diversity heuristic and the int8 codes the walk runs on.
//!
//! A node's id is its position in `nodes`, and the position is what the SQL rows
//! store, so an insert appends and a compaction renumbers. Deleted nodes stay in
//! place with `live = false`: their edges still carry the walk, and only the
//! results skip them.

use crate::{Error, Result};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

pub(crate) const MAX_LEVEL: usize = 32;
pub(crate) const MAX_DIMENSION: usize = 65_536;

/// A tiny seeded generator. It has to be reproducible: a rebuild of the same
/// collection must draw the same levels, or two builds of one data set would
/// disagree and no test could compare them.
pub(crate) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn next_f64(&mut self) -> f64 {
        // 53 bits, the mantissa of an f64.
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Node {
    pub(crate) level: usize,
    pub(crate) links: Vec<Vec<u32>>,
}

impl Node {
    fn new(level: usize) -> Self {
        Self {
            level,
            links: (0..=level).map(|_| Vec::new()).collect(),
        }
    }
}

/// One score with its node, ordered the way both heaps need: by distance, then
/// by id so a tie is deterministic.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Scored {
    distance: f32,
    node: u32,
}

impl Eq for Scored {}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| self.node.cmp(&other.node))
    }
}

/// A reuse-once visited set: `marks` keeps the query stamp that last saw a
/// node, so a query costs no allocation and does not clear the array.
#[derive(Debug, Default)]
pub(crate) struct Visited {
    pub(crate) marks: Vec<u32>,
    pub(crate) stamp: u32,
}

impl Visited {
    pub(crate) fn start(&mut self, nodes: usize) {
        if self.marks.len() < nodes {
            self.marks.resize(nodes, 0);
        }
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.marks.fill(0);
            self.stamp = 1;
        }
    }

    pub(crate) fn visit(&mut self, node: u32) -> bool {
        let slot = &mut self.marks[node as usize];
        if *slot == self.stamp {
            return false;
        }
        *slot = self.stamp;
        true
    }
}

/// How a node's vector is held for the walk. Float32 is exact and costs four
/// bytes per dimension; int8 spends one and reranks the answer on the values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Precision {
    F32,
    I8,
}

impl Precision {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Precision::F32 => "f32",
            Precision::I8 => "i8",
        }
    }

    pub(crate) fn parse(text: &str) -> Precision {
        if text == "f32" {
            Precision::F32
        } else {
            Precision::I8
        }
    }
}

/// A query prepared in the collection's precision, so the walk does not
/// re-quantise it at every candidate.
pub(crate) enum Prepared {
    F32(Vec<f32>),
    I8(Vec<i8>),
}

pub(crate) struct Sampled {
    precision: Precision,
    dim: usize,
    scale: f32,
    f32_data: Vec<f32>,
    i8_data: Vec<i8>,
}

impl Sampled {
    pub(crate) fn new(precision: Precision, dim: usize, scale: f32) -> Self {
        Self {
            precision,
            dim,
            scale,
            f32_data: Vec::new(),
            i8_data: Vec::new(),
        }
    }

    pub(crate) fn precision(&self) -> Precision {
        self.precision
    }

    pub(crate) fn len(&self) -> usize {
        match self.precision {
            Precision::F32 => self.f32_data.len() / self.dim.max(1),
            Precision::I8 => self.i8_data.len() / self.dim.max(1),
        }
    }

    /// Append a row exactly as it was stored, without re-quantising it.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) {
        match self.precision {
            Precision::F32 => {
                for chunk in bytes.chunks_exact(4) {
                    self.f32_data
                        .push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
            Precision::I8 => self.i8_data.extend(bytes.iter().map(|byte| *byte as i8)),
        }
    }

    pub(crate) fn push(&mut self, vector: &[f32]) {
        match self.precision {
            Precision::F32 => self.f32_data.extend_from_slice(vector),
            Precision::I8 => self
                .i8_data
                .extend_from_slice(&quantize(vector, self.scale)),
        }
    }

    pub(crate) fn prepare(&self, vector: &[f32]) -> Prepared {
        match self.precision {
            Precision::F32 => Prepared::F32(vector.to_vec()),
            Precision::I8 => Prepared::I8(quantize(vector, self.scale)),
        }
    }

    fn at(&self, node: u32) -> (usize, usize) {
        let start = node as usize * self.dim;
        (start, start + self.dim)
    }

    pub(crate) fn distance(&self, metric: crate::Metric, query: &Prepared, node: u32) -> f32 {
        let start = node as usize * self.dim;
        // `prepare` is the only way to build a Prepared and it follows this
        // store's precision, so the variant picks the buffer.
        match query {
            Prepared::F32(query) => {
                exact_distance(metric, query, &self.f32_data[start..start + self.dim])
            }
            Prepared::I8(query) => coded_distance(
                metric,
                query,
                &self.i8_data[start..start + self.dim],
                self.scale,
            ),
        }
    }

    pub(crate) fn between(&self, metric: crate::Metric, a: u32, b: u32) -> f32 {
        let (a0, a1) = self.at(a);
        let (b0, b1) = self.at(b);
        match self.precision {
            Precision::F32 => {
                exact_distance(metric, &self.f32_data[a0..a1], &self.f32_data[b0..b1])
            }
            Precision::I8 => coded_distance(
                metric,
                &self.i8_data[a0..a1],
                &self.i8_data[b0..b1],
                self.scale,
            ),
        }
    }

    /// The stored vector as float32, for a rerank or a test.
    pub(crate) fn values(&self, node: u32) -> Vec<f32> {
        let start = node as usize * self.dim;
        match self.precision {
            Precision::F32 => self.f32_data[start..start + self.dim].to_vec(),
            Precision::I8 => self.i8_data[start..start + self.dim]
                .iter()
                .map(|value| f32::from(*value) * self.scale)
                .collect(),
        }
    }

    fn as_bytes(&self, node: u32) -> Vec<u8> {
        match self.precision {
            Precision::F32 => {
                let start = node as usize * self.dim;
                let mut bytes = Vec::with_capacity(self.dim * 4);
                for value in &self.f32_data[start..start + self.dim] {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                bytes
            }
            Precision::I8 => {
                let start = node as usize * self.dim;
                self.i8_data[start..start + self.dim]
                    .iter()
                    .map(|value| *value as u8)
                    .collect()
            }
        }
    }
}

pub(crate) fn exact_distance(metric: crate::Metric, a: &[f32], b: &[f32]) -> f32 {
    match metric {
        crate::Metric::Euclid => {
            let mut sum = 0.0;
            for (x, y) in a.iter().zip(b) {
                let d = x - y;
                sum += d * d;
            }
            sum.sqrt()
        }
        crate::Metric::Cosine => {
            let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
            let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
            let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
            if na * nb <= 1e-10 {
                1.0
            } else {
                1.0 - dot / (na * nb)
            }
        }
        crate::Metric::InnerProduct => -a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>(),
    }
}

fn coded_distance(metric: crate::Metric, a: &[i8], b: &[i8], scale: f32) -> f32 {
    let mut dot = 0i32;
    let mut square = 0i32;
    match metric {
        crate::Metric::Cosine | crate::Metric::InnerProduct => {
            for (x, y) in a.iter().zip(b) {
                dot += i32::from(*x) * i32::from(*y);
            }
        }
        crate::Metric::Euclid => {
            for (x, y) in a.iter().zip(b) {
                let d = i32::from(*x) - i32::from(*y);
                square += d * d;
            }
        }
    }
    let scale = scale * scale;
    match metric {
        crate::Metric::Cosine => 1.0 - dot as f32 * scale,
        crate::Metric::InnerProduct => -(dot as f32 * scale),
        crate::Metric::Euclid => (square as f32 * scale).sqrt(),
    }
}

pub(crate) struct Graph {
    pub(crate) dim: usize,
    pub(crate) metric: crate::Metric,
    pub(crate) m: usize,
    pub(crate) m0: usize,
    pub(crate) ef_construction: usize,
    pub(crate) vectors: Sampled,
    pub(crate) nodes: Vec<Node>,
    pub(crate) items: Vec<String>,
    pub(crate) live: Vec<bool>,
    pub(crate) entry: Option<u32>,
    pub(crate) max_level: usize,
    pub(crate) last_visited: usize,
    /// The nodes an insert rewrote, so the caller persists exactly those rows.
    touched: Vec<u32>,
    rng: SplitMix64,
    visited: Visited,
}

impl Graph {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dim: usize,
        metric: crate::Metric,
        m: usize,
        ef_construction: usize,
        precision: Precision,
        scale: f32,
        seed: u64,
    ) -> Result<Self> {
        if dim == 0 || dim > MAX_DIMENSION {
            return Err(Error::Invalid(format!(
                "vector dimension must be between 1 and {MAX_DIMENSION}, got {dim}"
            )));
        }
        if m < 2 {
            return Err(Error::Invalid(format!("M must be at least 2, got {m}")));
        }
        if ef_construction < m {
            return Err(Error::Invalid(format!(
                "ef_construction must be at least M={m}, got {ef_construction}"
            )));
        }
        Ok(Self {
            dim,
            metric,
            m,
            m0: m * 2,
            ef_construction,
            vectors: Sampled::new(precision, dim, scale),
            nodes: Vec::new(),
            items: Vec::new(),
            live: Vec::new(),
            entry: None,
            max_level: 0,
            last_visited: 0,
            touched: Vec::new(),
            rng: SplitMix64::new(seed),
            visited: Visited::default(),
        })
    }

    pub(crate) fn scale(&self) -> f32 {
        self.vectors.scale
    }

    pub(crate) fn precision(&self) -> Precision {
        self.vectors.precision()
    }

    /// Rebuild the walk state from the rows a previous process wrote. The entry
    /// is the first node to reach the highest level, the same rule an insert
    /// follows, so a reload and a fresh build agree.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore(
        dim: usize,
        metric: crate::Metric,
        m: usize,
        ef_construction: usize,
        precision: Precision,
        scale: f32,
        seed: u64,
        nodes: Vec<Node>,
        vectors: Sampled,
        items: Vec<String>,
        live: Vec<bool>,
    ) -> Result<Self> {
        let mut graph = Self::new(dim, metric, m, ef_construction, precision, scale, seed)?;
        let mut max_level = 0;
        let mut entry = None;
        for (index, node) in nodes.iter().enumerate() {
            if entry.is_none() || node.level > max_level {
                max_level = node.level;
                entry = Some(index as u32);
            }
        }
        graph.nodes = nodes;
        graph.vectors = vectors;
        graph.items = items;
        graph.live = live;
        graph.entry = entry;
        graph.max_level = max_level;
        Ok(graph)
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn live(&self) -> usize {
        self.live.iter().filter(|live| **live).count()
    }

    /// The stored vector as float32, for a rerank or a test.
    pub(crate) fn values_of(&self, node: u32) -> Vec<f32> {
        self.vectors.values(node)
    }

    /// The bytes a node row carries: float32 or int8, matching the precision.
    pub(crate) fn bytes_of(&self, node: u32) -> Vec<u8> {
        self.vectors.as_bytes(node)
    }

    pub(crate) fn insert(&mut self, vector: &[f32], item: String) -> Result<u32> {
        if vector.len() != self.dim {
            return Err(Error::Invalid(format!(
                "collection holds {} dimensions, got {}",
                self.dim,
                vector.len()
            )));
        }
        self.touched.clear();
        let level = self.random_level();
        let node = self.nodes.len() as u32;
        self.nodes.push(Node::new(level));
        self.vectors.push(vector);
        self.items.push(item);
        self.live.push(true);
        self.touched.push(node);
        let query = self.vectors.prepare(vector);
        let Some(mut entry) = self.entry else {
            self.entry = Some(node);
            self.max_level = level;
            return Ok(node);
        };
        let start = self.max_level.min(level);
        // Greedy descent above the node's own level, where it has no links.
        for layer in ((level + 1)..=self.max_level).rev() {
            entry = self.greedy(&query, entry, layer);
        }
        for layer in (0..=start).rev() {
            let candidates = self.search_layer(&query, &[entry], self.ef_construction, layer);
            let chosen = self.select(candidates, self.capacity(layer));
            self.set_links(node, layer, &chosen);
            for neighbour in chosen {
                self.add_link(neighbour, layer, node);
            }
            entry = self.nodes[node as usize].links[layer]
                .first()
                .copied()
                .unwrap_or(entry);
        }
        if level > self.max_level {
            self.max_level = level;
            self.entry = Some(node);
        }
        Ok(node)
    }

    /// Mark a node deleted. It keeps its edges, so the walk still crosses it.
    pub(crate) fn delete(&mut self, node: u32) -> Result<()> {
        let Some(live) = self.live.get_mut(node as usize) else {
            return Err(Error::Missing(format!("vector node {node}")));
        };
        if !*live {
            return Err(Error::Missing(format!("vector node {node}")));
        }
        *live = false;
        Ok(())
    }

    /// The `k` nearest live nodes to `query`, at search width `ef`.
    pub(crate) fn search(&mut self, query: &[f32], ef: usize, k: usize) -> Option<Vec<(f32, u32)>> {
        let entry = self.entry?;
        let ef = ef.max(k.max(1));
        let query = self.vectors.prepare(query);
        let mut ep = entry;
        for layer in (1..=self.max_level).rev() {
            ep = self.greedy(&query, ep, layer);
        }
        let candidates = self.search_layer(&query, &[ep], ef, 0);
        let mut found: Vec<(f32, u32)> = candidates
            .into_iter()
            .filter(|(_, node)| self.live[*node as usize])
            .take(k)
            .collect();
        if found.is_empty() {
            // Every candidate at the entry was deleted; fall back to the best
            // live node the graph holds rather than reporting nothing.
            found = (0..self.nodes.len() as u32)
                .filter(|index| self.live[*index as usize])
                .map(|index| {
                    (
                        self.vectors.distance(self.metric, &query, index),
                        index,
                    )
                })
                .collect();
            found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            found.truncate(k);
        }
        Some(found)
    }

    fn capacity(&self, layer: usize) -> usize {
        if layer == 0 { self.m0 } else { self.m }
    }

    pub(crate) fn random_level(&mut self) -> usize {
        let multiplier = 1.0 / (self.m as f64).ln();
        let value = -self.rng.next_f64().max(f64::MIN_POSITIVE).ln() * multiplier;
        (value as usize).min(MAX_LEVEL)
    }

    fn set_links(&mut self, node: u32, layer: usize, links: &[u32]) {
        self.nodes[node as usize].links[layer] = links.to_vec();
        self.touched.push(node);
    }

    /// The nodes whose link lists the last insert changed, the new one included.
    pub(crate) fn touched(&self) -> &[u32] {
        &self.touched
    }

    pub(crate) fn add_link(&mut self, node: u32, layer: usize, link: u32) {
        if self.nodes[node as usize].level < layer {
            return;
        }
        let capacity = self.capacity(layer);
        let mut links = self.nodes[node as usize].links[layer].clone();
        if links.contains(&link) {
            return;
        }
        links.push(link);
        if links.len() > capacity {
            let mut scored: Vec<(f32, u32)> = links
                .iter()
                .map(|other| (self.vectors.between(self.metric, node, *other), *other))
                .collect();
            scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            links = self.select(scored, capacity);
        }
        self.nodes[node as usize].links[layer] = links;
        self.touched.push(node);
    }

    /// The diversity heuristic: a candidate survives only when it is closer to
    /// the query than to any neighbour already kept. Plain nearest-M selection
    /// leaves dense clusters reachable through one node, which is where recall
    /// gets lost.
    fn select(&self, mut candidates: Vec<(f32, u32)>, m: usize) -> Vec<u32> {
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut kept: Vec<u32> = Vec::with_capacity(m);
        for (distance, candidate) in candidates {
            if kept.len() == m {
                break;
            }
            let mut diverse = true;
            for other in &kept {
                if self.vectors.between(self.metric, candidate, *other) < distance {
                    diverse = false;
                    break;
                }
            }
            if diverse {
                kept.push(candidate);
            }
        }
        kept
    }

    fn greedy(&self, query: &Prepared, entry: u32, layer: usize) -> u32 {
        let mut current = entry;
        let mut best = self.vectors.distance(self.metric, query, current);
        loop {
            let mut moved = false;
            for neighbour in &self.nodes[current as usize].links[layer] {
                let distance = self.vectors.distance(self.metric, query, *neighbour);
                if distance < best {
                    best = distance;
                    current = *neighbour;
                    moved = true;
                }
            }
            if !moved {
                return current;
            }
        }
    }

    pub(crate) fn search_layer(
        &mut self,
        query: &Prepared,
        entries: &[u32],
        ef: usize,
        layer: usize,
    ) -> Vec<(f32, u32)> {
        let ef = ef.max(1);
        // A dataset with no neighbour structure can keep admitting candidates
        // by a hair, and the walk would then touch the whole graph. The bound
        // keeps the worst case at a multiple of ef; the recall measurement is
        // what tells the caller what the bound cost.
        let budget = ef.saturating_mul(128).max(1024);
        let mut visited_count = 0usize;
        self.visited.start(self.nodes.len());
        let mut candidates: BinaryHeap<Reverse<Scored>> = BinaryHeap::with_capacity(ef);
        let mut results: BinaryHeap<Scored> = BinaryHeap::with_capacity(ef + 1);
        for entry in entries {
            if !self.visited.visit(*entry) {
                continue;
            }
            let scored = Scored {
                distance: self.vectors.distance(self.metric, query, *entry),
                node: *entry,
            };
            candidates.push(Reverse(scored));
            results.push(scored);
        }
        while results.len() > ef {
            results.pop();
        }
        while let Some(Reverse(closest)) = candidates.pop() {
            // Every push into the candidate heap pushes into the results heap,
            // and the results heap never drops below one element.
            let worst = results
                .peek()
                .expect("results is never empty while candidates are");
            if results.len() >= ef && closest.distance > worst.distance {
                break;
            }
            let neighbours = self.nodes[closest.node as usize].links[layer].clone();
            for neighbour in neighbours {
                if !self.visited.visit(neighbour) {
                    continue;
                }
                self.last_visited += 1;
                visited_count += 1;
                if visited_count > budget {
                    break;
                }
                let distance = self.vectors.distance(self.metric, query, neighbour);
                let admit = results.len() < ef
                    || results
                        .peek()
                        .is_some_and(|worst| distance < worst.distance);
                if admit {
                    let scored = Scored {
                        distance,
                        node: neighbour,
                    };
                    candidates.push(Reverse(scored));
                    results.push(scored);
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }
        let mut found: Vec<(f32, u32)> = results
            .into_vec()
            .into_iter()
            .map(|scored| (scored.distance, scored.node))
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        found
    }
}

/// Quantise a vector to int8 against the collection's scale. Values outside the
/// scale saturate; the exact float32 rerank is what the answer reports, so a
/// saturated code only costs a little traversal accuracy.
pub(crate) fn quantize(vector: &[f32], scale: f32) -> Vec<i8> {
    let inverse = if scale > 0.0 { 1.0 / scale } else { 0.0 };
    vector
        .iter()
        .map(|value| (value * inverse).round().clamp(-127.0, 127.0) as i8)
        .collect()
}

/// Pack a node's link lists: one byte of level count, then per level a u32 count
/// and its node ids, little endian.
pub(crate) fn encode_links(node: &Node) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(1 + node.links.len() * 32);
    bytes.push(node.level as u8);
    for links in &node.links {
        bytes.extend_from_slice(&(links.len() as u32).to_le_bytes());
        for link in links {
            bytes.extend_from_slice(&link.to_le_bytes());
        }
    }
    bytes
}

pub(crate) fn decode_links(bytes: &[u8]) -> Result<(usize, Vec<Vec<u32>>)> {
    let Some((&level, mut rest)) = bytes.split_first() else {
        return Err(Error::Invalid("vector node has no link header".into()));
    };
    let level = usize::from(level);
    if level > MAX_LEVEL {
        return Err(Error::Invalid(format!(
            "vector node level {level} exceeds {MAX_LEVEL}"
        )));
    }
    let mut links = Vec::with_capacity(level + 1);
    for _ in 0..=level {
        if rest.len() < 4 {
            return Err(Error::Invalid("vector node links are truncated".into()));
        }
        let count = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        rest = &rest[4..];
        if rest.len() < count * 4 {
            return Err(Error::Invalid("vector node links are truncated".into()));
        }
        let mut list = Vec::with_capacity(count);
        for index in 0..count {
            let at = index * 4;
            list.push(u32::from_le_bytes([
                rest[at],
                rest[at + 1],
                rest[at + 2],
                rest[at + 3],
            ]));
        }
        rest = &rest[count * 4..];
        links.push(list);
    }
    Ok((level, links))
}
