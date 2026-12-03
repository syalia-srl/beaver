use crate::vector_graph::{
    Graph, Node, Precision, Sampled, decode_links, encode_links, exact_distance,
};
use crate::{Database, Error, Result, Session, check_cancel, events, operation::Owner};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

/// The score a collection ranks by. `distance` on a hit is always "smaller is
/// closer": the euclidean length, `1 - cosine`, or the negated inner product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Euclid,
    Cosine,
    InnerProduct,
}

impl Metric {
    pub fn as_str(self) -> &'static str {
        match self {
            Metric::Euclid => "euclid",
            Metric::Cosine => "cosine",
            Metric::InnerProduct => "ip",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "euclid" | "euclidean" | "l2" => Ok(Metric::Euclid),
            "cosine" | "cos" => Ok(Metric::Cosine),
            "ip" | "inner" | "dot" => Ok(Metric::InnerProduct),
            other => Err(Error::Invalid(format!(
                "unknown vector metric {other:?}: use euclid, cosine or ip"
            ))),
        }
    }
}

pub const DEFAULT_EXACT_BYTES: usize = 48 * 1024 * 1024;
pub const MAX_DIMENSION: usize = 65_536;

/// Everything a collection is created with. A collection that already exists
/// keeps its own values; these only apply when it is created, or when the
/// caller passes them through `vectors_with`.
#[derive(Debug, Clone)]
pub struct VectorOptions {
    pub dim: Option<usize>,
    pub metric: Metric,
    pub exact_bytes: usize,
    pub m: usize,
    pub ef_construction: usize,
    /// Whether the caller chose the metric explicitly, so opening an existing
    /// collection with the defaults does not fight the stored one.
    pub explicit: bool,
}

impl Default for VectorOptions {
    fn default() -> Self {
        Self {
            dim: None,
            metric: Metric::Cosine,
            exact_bytes: DEFAULT_EXACT_BYTES,
            m: 16,
            ef_construction: 200,
            explicit: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub dim: usize,
    pub metric: Metric,
    pub m: usize,
    pub ef_construction: usize,
    pub seed: u64,
    pub next_node: u64,
    pub exact_bytes: usize,
    pub code_scale: f32,
    pub precision: Precision,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorItem {
    pub id: String,
    pub vector: Vec<f32>,
    pub metadata: Option<String>,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub id: String,
    pub distance: f32,
    pub vector: Vec<f32>,
    pub metadata: Option<String>,
    pub score: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchStats {
    pub exact: bool,
    pub ef: u32,
    pub visited: u32,
    pub recall_estimate: Option<f32>,
    pub saturated: bool,
    pub filter_walk: bool,
    pub millis: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    pub hits: Vec<Hit>,
    pub stats: SearchStats,
}

#[derive(Debug, Clone)]
pub struct Near {
    pub k: usize,
    pub recall: Option<f32>,
    pub exact: bool,
    pub filters: Vec<crate::field_index::Filter>,
    pub candidate_ids: Option<Vec<String>>,
}

impl Near {
    pub fn k(k: usize) -> Self {
        Self {
            k,
            recall: None,
            exact: false,
            filters: Vec::new(),
            candidate_ids: None,
        }
    }

    pub fn recall(k: usize, recall: f32) -> Self {
        Self {
            k,
            recall: Some(recall),
            exact: false,
            filters: Vec::new(),
            candidate_ids: None,
        }
    }

    pub fn exact(k: usize) -> Self {
        Self {
            k,
            recall: None,
            exact: true,
            filters: Vec::new(),
            candidate_ids: None,
        }
    }

    pub fn filtered(k: usize, filters: Vec<crate::field_index::Filter>) -> Self {
        Self {
            k,
            recall: None,
            exact: false,
            filters,
            candidate_ids: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub collection: String,
    pub dim: usize,
    pub metric: String,
    pub count: u64,
    pub tier: &'static str,
    pub exact_bytes: usize,
    pub indexed: u64,
    pub tombstones: u64,
    pub legacy_lsh: bool,
    pub arena_bytes: usize,
    pub calibrated: bool,
    pub stale: bool,
}

#[derive(Clone)]
pub struct Vectors {
    owner: Owner,
    name: String,
    options: VectorOptions,
}

impl Database {
    /// Open or create a vector collection with the defaults: cosine, dimension
    /// fixed by the first vector, 48 MiB of values scanned exactly.
    pub fn vectors(&self, name: &str) -> Result<Vectors> {
        Vectors::new(
            Owner::Database(self.clone()),
            name,
            VectorOptions::default(),
        )
    }

    pub fn vectors_with(&self, name: &str, mut options: VectorOptions) -> Result<Vectors> {
        options.explicit = true;
        Vectors::new(Owner::Database(self.clone()), name, options)
    }
}

impl Session {
    pub fn vectors(&self, name: &str) -> Result<Vectors> {
        Vectors::new(
            Owner::Session(self.borrowed()),
            name,
            VectorOptions::default(),
        )
    }

    pub fn vectors_with(&self, name: &str, mut options: VectorOptions) -> Result<Vectors> {
        options.explicit = true;
        Vectors::new(Owner::Session(self.borrowed()), name, options)
    }
}

const ROW: &str = "SELECT vector, metadata FROM __beaver_vectors__
                   WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?";
const INSERT: &str = "INSERT OR REPLACE INTO __beaver_vectors__
                      (collection, item_id, vector, metadata) VALUES (?,?,?,?)";
const CONFIG: &str = "SELECT dim, metric, m, ef_construction, seed, next_node, exact_bytes,
                             code_scale, precision
                      FROM __beaver_vector_config__ WHERE collection COLLATE BINARY=?";
const CREATE_CONFIG: &str = "INSERT INTO __beaver_vector_config__
                      (collection, dim, metric, m, ef_construction, seed, next_node,
                       exact_bytes, code_scale, precision)
                      VALUES (?,?,?,?,?,?,?,?,?,?)";
const DELETE_ITEM: &str = "DELETE FROM __beaver_vectors__
     WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?";
const CONTAINS: &str = "SELECT EXISTS(SELECT 1 FROM __beaver_vectors__
     WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?)";
const CLEAR_VALUES: &str = "DELETE FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?";
const CLEAR_NODES: &str = "DELETE FROM __beaver_vector_nodes__ WHERE collection COLLATE BINARY=?";
const ITEMS: &str = "SELECT item_id, vector FROM __beaver_vectors__
     WHERE collection COLLATE BINARY=? ORDER BY item_id";
// Existing nodes only gain or lose links. Preserve their tombstone state;
// replacing the row could evict another node through the live-item index.
const NODE_ROW: &str = "INSERT INTO __beaver_vector_nodes__
     (collection, node, item_id, level, links, code, deleted) VALUES (?,?,?,?,?,?,0)
     ON CONFLICT(collection, node) DO UPDATE SET links=excluded.links";
const PROGRESS: &str = "UPDATE __beaver_vector_config__
     SET next_node=?, code_scale=?, precision=? WHERE collection COLLATE BINARY=?";
const GRAPH_ROWS: &str = "SELECT node, item_id, level, links, code, deleted
     FROM __beaver_vector_nodes__ WHERE collection COLLATE BINARY=? ORDER BY node";
const NEXT_NODE: &str =
    "UPDATE __beaver_vector_config__ SET next_node=? WHERE collection COLLATE BINARY=?";
const RETIRE_NODE: &str = "UPDATE __beaver_vector_nodes__ SET deleted=1
     WHERE collection COLLATE BINARY=? AND node=?";
const COUNT: &str = "SELECT count(*) FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?";
const SCALE_ROWS: &str = "SELECT vector FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?";
const GROUND_ROWS: &str =
    "SELECT item_id, vector FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?";
const NODES_COUNT: &str = "SELECT count(*) FROM __beaver_vector_nodes__
     WHERE collection COLLATE BINARY=? AND deleted=?";
const SAMPLE_QUERY: &str = "SELECT vector FROM __beaver_vectors__
     WHERE collection COLLATE BINARY=? ORDER BY item_id LIMIT 1 OFFSET ?";
// Prefix the timestamp with the ranking version to preserve the table layout.
// Older writers stored bare timestamps, so their curves require recalibration.
const CALIBRATION_PREFIX: &str = "rank-v1:";
const CALIBRATION_POINTS: &str = "SELECT ef, recall, recall_sd, samples
     FROM __beaver_vector_calibration__
     WHERE collection COLLATE BINARY=? AND k=? AND measured_at GLOB ? ORDER BY ef";
const CLEAR_CALIBRATION: &str = "DELETE FROM __beaver_vector_calibration__
     WHERE collection COLLATE BINARY=? AND k=?";
const SAVE_CALIBRATION: &str = "INSERT INTO __beaver_vector_calibration__
     (collection, k, ef, recall, recall_sd, p95_us, samples, measured_at, count_at)
     VALUES (?,?,?,?,?,?,?,?,?)";

impl Vectors {
    fn new(owner: Owner, name: &str, options: VectorOptions) -> Result<Self> {
        if name.is_empty() {
            return Err(Error::Invalid(
                "vector collection name must be nonempty".into(),
            ));
        }
        if let Some(dim) = options.dim {
            check_dim(dim)?;
        }
        Ok(Self {
            owner,
            name: name.to_owned(),
            options,
        })
    }

    fn cache_id(&self) -> Option<u64> {
        match &self.owner {
            Owner::Database(db) => Some(db.vector_cache_id),
            Owner::Session(_) => None,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    async fn operate<T: Send + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection, &str, &AtomicFlag) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate(write, move |c, flag| operation(c, &name, flag))
            .await
    }

    async fn operate_notify<T: Send + 'static>(
        &self,
        notices: Vec<events::AutoEvent>,
        operation: impl FnOnce(&Connection, &str, &AtomicFlag) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let name = self.name.clone();
        self.owner
            .operate_notify(notices, move |c, flag| operation(c, &name, flag))
            .await
    }

    fn topic(&self) -> events::Topic {
        events::topic(&self.owner.database(), "vectors", &self.name)
    }

    /// Store a vector, replacing the item if it exists. The dimension comes
    /// from the first write and is enforced afterwards.
    pub async fn set(&self, id: &str, vector: Vec<f32>) -> Result<()> {
        self.set_with(id, vector, None).await
    }

    pub async fn set_with(
        &self,
        id: &str,
        vector: Vec<f32>,
        metadata: Option<String>,
    ) -> Result<()> {
        let id = id.to_owned();
        let options = self.options.clone();
        let notices = self
            .topic()
            .event("set", || Some(json!({"id": &id})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            require_writable_vectors(c, name)?;
            write_vector(c, name, &options, &id, &vector, metadata.as_deref())?;
            let config = effective_config(c, name, options.metric)?
                .ok_or_else(|| Error::Missing(format!("vector collection {name:?}")))?;
            maintain_insert(c, name, &config, &id, &vector)
        })
        .await
    }

    /// Store many vectors in one transaction. The dimension is validated once
    /// and the rows go through one prepared statement, which is the path a bulk
    /// load should take. An existing index is maintained row by row.
    pub async fn set_many(&self, rows: Vec<(String, Vec<f32>)>) -> Result<usize> {
        let options = self.options.clone();
        self.operate(true, move |c, name, _| {
            if !rows.is_empty() {
                require_writable_vectors(c, name)?;
            }
            let config = match effective_config(c, name, options.metric)? {
                Some(config) => config,
                None => {
                    let Some((_, first)) = rows.first() else {
                        return Ok(0);
                    };
                    validate(first, options.metric)?;
                    if let Some(dim) = options.dim {
                        if dim != first.len() {
                            return Err(Error::Invalid(format!(
                                "collection {name:?} was opened with {dim} dimensions, got {}",
                                first.len()
                            )));
                        }
                    }
                    let config = Config {
                        dim: first.len(),
                        metric: options.metric,
                        m: options.m,
                        ef_construction: options.ef_construction,
                        seed: seed_of(name),
                        next_node: 1,
                        exact_bytes: options.exact_bytes,
                        code_scale: 0.0,
                        precision: Precision::I8,
                    };
                    insert_config(c, name, &config)?;
                    config
                }
            };
            let indexed = nodes(c, name, false)? + nodes(c, name, true)? > 0;
            let mut statement = {
                let mut statement = c.prepare_cached(INSERT)?;
                for (id, vector) in &rows {
                    if vector.len() != config.dim {
                        return Err(Error::Invalid(format!(
                            "collection {name:?} holds {} dimensions, got {}",
                            config.dim,
                            vector.len()
                        )));
                    }
                    validate(vector, config.metric)?;
                    statement.execute(params![name, id, encode(vector), Option::<String>::None])?;
                }
                statement
            };
            let _ = &mut statement;
            if indexed && !rows.is_empty() {
                let mut graph = load_graph(c, name, &config)?;
                for (id, vector) in &rows {
                    insert_node(c, name, &mut graph, config.metric, id, vector)?;
                }
            }
            Ok(rows.len())
        })
        .await
    }

    /// Store a vector given as little-endian float32 bytes, the path the
    /// Python and browser bindings take.
    pub async fn set_bytes(
        &self,
        id: &str,
        bytes: Vec<u8>,
        metadata: Option<String>,
    ) -> Result<()> {
        let vector = decode(&bytes)?;
        self.set_with(id, vector, metadata).await
    }

    pub async fn get(&self, id: &str) -> Result<Vec<f32>> {
        self.fetch(id).await.map(|item| item.vector)
    }

    pub async fn fetch(&self, id: &str) -> Result<VectorItem> {
        let wanted = id.to_owned();
        self.operate(false, move |c, name, _| {
            let row = c
                .query_row(ROW, params![name, wanted], |row| {
                    let bytes: Vec<u8> = row.get(0)?;
                    Ok((bytes, row.get::<_, Option<String>>(1)?))
                })
                .optional()?
                .ok_or(Error::Missing(wanted.clone()))?;
            Ok(VectorItem {
                id: wanted.clone(),
                vector: decode(&row.0)?,
                metadata: row.1,
                score: 0.0,
            })
        })
        .await
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let wanted = id.to_owned();
        let fallback = self.options.metric;
        let notices = self
            .topic()
            .event("delete", || Some(json!({"id": &wanted})))
            .into_iter()
            .collect();
        self.operate_notify(notices, move |c, name, _| {
            // 2.5 ran both DELETEs unconditionally and returned; deleting an
            // absent id was a successful no-op that still published `delete`.
            require_writable_vectors(c, name)?;
            c.execute(DELETE_ITEM, params![name, wanted])?;
            if let Some(config) = effective_config(c, name, fallback)? {
                retire_item(c, name, &config, &wanted)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn contains(&self, id: &str) -> Result<bool> {
        let wanted = id.to_owned();
        self.operate(false, move |c, name, _| {
            let found = c.query_row(CONTAINS, params![name, wanted], |row| row.get(0))?;
            Ok(found)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count(c, name)).await
    }

    pub async fn clear(&self) -> Result<()> {
        self.operate(true, |c, name, _| {
            require_writable_vectors(c, name)?;
            c.execute(CLEAR_VALUES, [name])?;
            c.execute(CLEAR_NODES, [name])?;
            Ok(())
        })
        .await
    }

    /// The nearest `k` vectors. Exact while the collection's values fit the
    /// exact budget; above it the graph answers, and `stats` says which ran.
    pub async fn near(&self, query: Vec<f32>, options: Near) -> Result<Search> {
        if query.is_empty() {
            return Err(Error::Invalid("query vector must be nonempty".into()));
        }
        let started = now();
        let fallback = self.options.metric;
        let cache_id = self.cache_id();
        self.operate(false, move |c, name, flag| {
            search(c, name, &query, options, fallback, flag, started, cache_id)
        })
        .await
    }

    /// Build (or rebuild) the graph from the values already stored, replacing
    /// any previous index. The scale is the largest component of the data, so
    /// int8 spends its whole range on the values that exist.
    pub async fn create_index(&self) -> Result<IndexReport> {
        let started = now();
        let options = self.options.clone();
        self.operate(true, move |c, name, _| {
            build_index(c, name, &options, started)
        })
        .await
    }

    /// Rebuild after churn, renumbering nodes and dropping tombstones.
    pub async fn rebuild(&self) -> Result<IndexReport> {
        self.create_index().await
    }

    /// Measure what the graph actually retrieves at each search width, on
    /// sampled queries whose true neighbours come from one pass over the
    /// values. `near(recall=..)` uses this sample estimate to choose a width.
    /// A particular query can have different recall. Persisting
    /// the curve is a write, so a read-only handle refuses before sampling.
    pub async fn calibrate(&self, k: usize, samples: usize) -> Result<Calibration> {
        if self.owner.database().read_only() {
            return Err(Error::ReadOnly);
        }
        let started = now();
        let options = self.options.clone();
        let samples = samples.clamp(2, 512);
        let k = k.max(1);
        // The sampling pass reads only; the short second pass persists the
        // curve. A read-only handle refused before either pass, so a caller
        // never pays for a measurement it cannot keep.
        let (calibration, count_at) = self
            .operate(false, move |c, name, flag| {
                calibrate(c, name, &options, k, samples, flag, started)
            })
            .await?;
        let name = self.name.clone();
        let points = calibration.points.clone();
        let measured_k = calibration.k;
        self.operate(true, move |c, _, _| {
            save_calibration(c, &name, measured_k, &points, count_at)
        })
        .await?;
        Ok(calibration)
    }

    pub async fn config(&self) -> Result<Config> {
        self.operate(false, |c, name, _| {
            load_config(c, name)?
                .ok_or_else(|| Error::Missing(format!("vector collection {name:?}")))
        })
        .await
    }

    pub async fn stats(&self) -> Result<Stats> {
        let name = self.name.clone();
        let fallback = self.options.metric;
        let cache_id = self.cache_id();
        self.operate(false, move |c, _, _| {
            let config = effective_config(c, &name, fallback)?;
            let (count, indexed, tombstones, arena) = match &config {
                Some(_) => (
                    count(c, &name)?,
                    nodes(c, &name, false)?,
                    nodes(c, &name, true)?,
                    CachedSnapshot::new(c, &name, cache_id)?
                        .map_or(0, |snapshot| snapshot.arena_bytes()),
                ),
                None => (0, 0, 0, 0),
            };
            let bytes = config
                .as_ref()
                .map(|config| count as usize * config.dim * 4)
                .unwrap_or(0);
            let calibrated_at: Option<i64> = c
                .query_row(
                    "SELECT max(count_at) FROM __beaver_vector_calibration__
                     WHERE collection COLLATE BINARY=? AND measured_at GLOB ?",
                    params![name, format!("{CALIBRATION_PREFIX}*")],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let exact_bytes = config
                .as_ref()
                .map(|config| config.exact_bytes)
                .unwrap_or(DEFAULT_EXACT_BYTES);
            Ok(Stats {
                collection: name.clone(),
                dim: config.as_ref().map(|c| c.dim).unwrap_or(0),
                metric: config
                    .as_ref()
                    .map(|c| c.metric.as_str().to_owned())
                    .unwrap_or_default(),
                count,
                tier: if bytes <= exact_bytes {
                    "scan"
                } else {
                    "graph"
                },
                exact_bytes,
                indexed,
                tombstones,
                legacy_lsh: crate::vectors_schema::legacy_lsh(c, &name)?,
                arena_bytes: arena,
                calibrated: calibrated_at.is_some(),
                stale: calibrated_at
                    .map(|at| (count as f64 - at as f64).abs() > 0.05 * at.max(1) as f64)
                    .unwrap_or(false),
            })
        })
        .await
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexReport {
    pub nodes: u64,
    pub levels: usize,
    pub scale: f32,
    pub millis: f32,
}

fn build_index(
    c: &Connection,
    name: &str,
    options: &VectorOptions,
    started: f64,
) -> Result<IndexReport> {
    let Some(config) = effective_config(c, name, options.metric)? else {
        let Some(dim) = options.dim else {
            return Err(Error::Missing(format!(
                "vector collection {name:?} has no vector to take a dimension from"
            )));
        };
        let config = Config {
            dim,
            metric: options.metric,
            m: options.m,
            ef_construction: options.ef_construction,
            seed: seed_of(name),
            next_node: 1,
            exact_bytes: options.exact_bytes,
            code_scale: 0.0,
            precision: Precision::I8,
        };
        insert_config(c, name, &config)?;
        return Ok(IndexReport {
            nodes: 0,
            levels: 0,
            scale: 0.0,
            millis: ((now() - started) * 1000.0) as f32,
        });
    };
    let total = count(c, name)?;
    let precision = precision_for(total as usize, config.dim);
    let scale = if precision == Precision::I8 {
        code_scale(c, name, &config)?
    } else {
        0.0
    };
    let mut graph = Graph::new(
        config.dim,
        config.metric,
        config.m,
        config.ef_construction,
        precision,
        scale,
        config.seed,
    )
    .map_err(|error| Error::Invalid(format!("cannot build the vector index: {error}")))?;
    c.execute(CLEAR_NODES, [name])?;
    {
        let mut statement = c.prepare_cached(ITEMS)?;
        let mut rows = statement.query([name])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let bytes: Vec<u8> = row.get(1)?;
            if bytes.len() != config.dim * 4 {
                return Err(Error::Invalid(format!(
                    "vector {id:?} has {} bytes, expected {}",
                    bytes.len(),
                    config.dim * 4
                )));
            }
            let vector = normalize(config.metric, &decode(&bytes)?);
            graph.insert(&vector, id)?;
        }
    }
    write_nodes(c, name, &graph)?;
    save_progress(c, name, &graph, scale)?;
    Ok(IndexReport {
        nodes: count(c, name)?,
        levels: 0,
        scale,
        millis: ((now() - started) * 1000.0) as f32,
    })
}

/// The int8 step of the collection. Cosine normalises first, so the scale is
/// always 1/127; the other metrics pay one pass over the values.
fn code_scale(c: &Connection, name: &str, config: &Config) -> Result<f32> {
    // Always from the data: a normalised vector has components far below 1,
    // and a fixed 1/127 would spend five of the eight code bits on values that
    // never occur, which is enough noise to lose near-ties.
    let mut statement = c.prepare_cached(SCALE_ROWS)?;
    let mut rows = statement.query([name])?;
    let mut worst = 0.0f32;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        for value in normalize(config.metric, &decode(&bytes)?) {
            worst = worst.max(value.abs());
        }
    }
    if worst <= 0.0 {
        return Ok(1.0 / 127.0);
    }
    Ok(worst / 127.0)
}

fn normalize(metric: Metric, vector: &[f32]) -> Vec<f32> {
    if metric != Metric::Cosine {
        return vector.to_vec();
    }
    let length = norm(vector);
    if length <= 1e-10 {
        return vector.to_vec();
    }
    vector.iter().map(|value| value / length).collect()
}

fn write_nodes(c: &Connection, name: &str, graph: &Graph) -> Result<()> {
    let mut statement = c.prepare_cached(NODE_ROW)?;
    for (index, node) in graph.nodes.iter().enumerate() {
        let links = encode_links(node);
        let code = graph.bytes_of(index as u32);
        statement.execute(params![
            name,
            index as i64,
            &graph.items[index],
            node.level as i64,
            links,
            code
        ])?;
    }
    Ok(())
}

fn save_progress(c: &Connection, name: &str, graph: &Graph, _scale: f32) -> Result<()> {
    let values = params![
        graph.len() as i64,
        f64::from(graph.scale()),
        graph.precision().as_str(),
        name
    ];
    c.execute(PROGRESS, values)?;
    Ok(())
}

/// Float32 for a collection whose values fit the arena budget; int8 when they
/// do not. The walk is exact in ranking below the line and approximate above it.
const F32_ARENA_BUDGET: usize = 512 * 1024 * 1024;

fn precision_for(count: usize, dim: usize) -> Precision {
    if count * dim * 4 <= F32_ARENA_BUDGET {
        Precision::F32
    } else {
        Precision::I8
    }
}

fn graph_for(
    c: &Connection,
    name: &str,
    config: &Config,
    cached: Option<(&CachedSnapshot, u64)>,
) -> Result<Arc<Mutex<Graph>>> {
    if let Some((snapshot, _)) = cached {
        let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(graph) = guard.get_graph(&snapshot.key, snapshot.version) {
            return Ok(graph);
        }
    }
    let graph = Arc::new(Mutex::new(load_graph(c, name, config)?));
    if let Some((snapshot, count)) = cached {
        let mut guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        guard.put_graph(
            snapshot.key.clone(),
            graph.clone(),
            snapshot.version,
            count,
            CACHE_BUDGET,
        );
    }
    Ok(graph)
}

fn load_graph(c: &Connection, name: &str, config: &Config) -> Result<Graph> {
    let mut statement = c.prepare_cached(GRAPH_ROWS)?;
    let mut rows = statement.query([name])?;
    let mut nodes = Vec::new();
    let mut items = Vec::new();
    let mut vectors = Sampled::new(
        config.precision,
        config.dim,
        config.code_scale.max(f32::MIN_POSITIVE),
    );
    let mut live = Vec::new();
    while let Some(row) = rows.next()? {
        let node: i64 = row.get(0)?;
        if node != nodes.len() as i64 {
            return Err(Error::UnsupportedSchema(format!(
                "vectors: node {node} is out of order, expected {}",
                nodes.len()
            )));
        }
        let item: String = row.get(1)?;
        let level: i64 = row.get(2)?;
        let links: Vec<u8> = row.get(3)?;
        let code: Vec<u8> = row.get(4)?;
        let deleted: i64 = row.get(5)?;
        let expected = match config.precision {
            Precision::F32 => config.dim * 4,
            Precision::I8 => config.dim,
        };
        if code.len() != expected {
            return Err(Error::UnsupportedSchema(format!(
                "vectors: node {node} holds {} bytes, expected {expected}",
                code.len()
            )));
        }
        let (packed_level, links) = decode_links(&links)?;
        if packed_level != level as usize {
            return Err(Error::UnsupportedSchema(format!(
                "vectors: node {node} level disagrees with its links"
            )));
        }
        nodes.push(Node {
            level: packed_level,
            links,
        });
        items.push(item);
        vectors.push_bytes(&code);
        live.push(deleted == 0);
    }
    Graph::restore(
        config.dim,
        config.metric,
        config.m,
        config.ef_construction,
        config.precision,
        config.code_scale.max(f32::MIN_POSITIVE),
        config.seed,
        nodes,
        vectors,
        items,
        live,
    )
}

/// Keep a live node when a value is replaced: the old node becomes a tombstone
/// and the new vector gets a node of its own, so no edge ever dangles.
fn maintain_insert(
    c: &Connection,
    name: &str,
    config: &Config,
    id: &str,
    vector: &[f32],
) -> Result<()> {
    if nodes(c, name, false)? + nodes(c, name, true)? == 0 {
        return Ok(());
    }
    let mut graph = load_graph(c, name, config)?;
    insert_node(c, name, &mut graph, config.metric, id, vector)
}

fn insert_node(
    c: &Connection,
    name: &str,
    graph: &mut Graph,
    metric: Metric,
    id: &str,
    vector: &[f32],
) -> Result<()> {
    retire(c, name, graph, id)?;
    graph.insert(&normalize(metric, vector), id.to_owned())?;
    // The insert rewrote its neighbours' link lists too; a row that is not
    // written now would come back without the reverse edge and strand the node.
    let mut touched = graph.touched().to_vec();
    touched.sort_unstable();
    touched.dedup();
    let mut statement = c.prepare_cached(NODE_ROW)?;
    for node in touched {
        let level = graph.nodes[node as usize].level;
        let links = encode_links(&graph.nodes[node as usize]);
        let code = graph.bytes_of(node);
        statement.execute(params![
            name,
            node as i64,
            &graph.items[node as usize],
            level as i64,
            links,
            code
        ])?;
    }
    c.execute(NEXT_NODE, params![graph.len() as i64, name])?;
    Ok(())
}

/// Mark the item's live node as deleted, in SQL and in the resident graph.
fn retire(c: &Connection, name: &str, graph: &mut Graph, id: &str) -> Result<()> {
    let node: Option<i64> = c
        .query_row(
            "SELECT node FROM __beaver_vector_nodes__
             WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=? AND deleted=0",
            params![name, id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(node) = node else {
        return Ok(());
    };
    c.execute(RETIRE_NODE, params![name, node])?;
    graph.delete(node as u32)?;
    Ok(())
}

fn retire_item(c: &Connection, name: &str, config: &Config, id: &str) -> Result<()> {
    if nodes(c, name, false)? == 0 {
        return Ok(());
    }
    let mut graph = load_graph(c, name, config)?;
    retire(c, name, &mut graph, id)
}

type AtomicFlag = std::sync::atomic::AtomicBool;

fn check_dim(dim: usize) -> Result<()> {
    if dim == 0 || dim > MAX_DIMENSION {
        return Err(Error::Invalid(format!(
            "vector dimension must be between 1 and {MAX_DIMENSION}, got {dim}"
        )));
    }
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<Vec<f32>> {
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err(Error::Invalid(format!(
            "vector payload is {} bytes, not a multiple of 4",
            bytes.len()
        )));
    }
    let mut vector = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        vector.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(vector)
}

fn encode(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn validate(vector: &[f32], metric: Metric) -> Result<()> {
    check_dim(vector.len())?;
    if let Some(bad) = vector.iter().position(|value| !value.is_finite()) {
        return Err(Error::Invalid(format!(
            "vector component {bad} is not a finite number"
        )));
    }
    if metric == Metric::Cosine && norm(vector) <= 1e-10 {
        return Err(Error::Invalid(
            "cosine needs a nonzero vector; it has no direction".into(),
        ));
    }
    Ok(())
}

fn norm(vector: &[f32]) -> f32 {
    dot(vector, vector).sqrt()
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn cosine_score(query: &[f32], values: &[f32], qnorm: f32) -> f32 {
    ((1.0 - dot(query, values) / (qnorm * norm(values) + 1e-10)) / 2.0).max(0.0)
}

fn rank_value(metric: Metric, query: &[f32], values: &[f32], qnorm: f32) -> f32 {
    match metric {
        Metric::Cosine => cosine_score(query, values, qnorm),
        _ => exact_distance(metric, query, values),
    }
}

fn require_writable_vectors(c: &Connection, name: &str) -> Result<()> {
    if crate::vectors_schema::legacy_lsh(c, name)? {
        return Err(Error::UnsupportedSchema(format!(
            "vector collection {name:?} has a Beaver 2.5 LSH projection; use Beaver 2.5 to write it"
        )));
    }
    Ok(())
}

fn write_vector(
    c: &Connection,
    name: &str,
    options: &VectorOptions,
    id: &str,
    vector: &[f32],
    metadata: Option<&str>,
) -> Result<()> {
    match effective_config(c, name, options.metric)? {
        Some(config) => {
            if vector.len() != config.dim {
                return Err(Error::Invalid(format!(
                    "collection {name:?} holds {} dimensions, got {}",
                    config.dim,
                    vector.len()
                )));
            }
            validate(vector, config.metric)?;
            // Adopt a collection 2.5 wrote: the values stay, the shape is ours.
            if load_config(c, name)?.is_none() {
                insert_config(c, name, &config)?;
            }
        }
        None => {
            validate(vector, options.metric)?;
            if let Some(dim) = options.dim {
                if dim != vector.len() {
                    return Err(Error::Invalid(format!(
                        "collection {name:?} was opened with {dim} dimensions, got {}",
                        vector.len()
                    )));
                }
            }
            let config = Config {
                dim: vector.len(),
                metric: options.metric,
                m: options.m,
                ef_construction: options.ef_construction,
                seed: seed_of(name),
                next_node: 1,
                exact_bytes: options.exact_bytes,
                code_scale: 0.0,
                precision: Precision::I8,
            };
            insert_config(c, name, &config)?;
        }
    }
    if c.prepare_cached(INSERT)?
        .execute(params![name, id, encode(vector), metadata])?
        != 1
    {
        return Err(Error::Invalid("vector was not stored".into()));
    }
    Ok(())
}

fn search(
    c: &Connection,
    name: &str,
    query: &[f32],
    options: Near,
    fallback: Metric,
    flag: &AtomicFlag,
    started: f64,
    cache_id: Option<u64>,
) -> Result<Search> {
    let Some(config) = effective_config(c, name, fallback)? else {
        return Ok(empty_search(started, true));
    };
    if query.len() != config.dim {
        return Err(Error::Invalid(format!(
            "collection {name:?} holds {} dimensions, got a query of {}",
            config.dim,
            query.len()
        )));
    }
    validate(query, config.metric)?;
    if options.k == 0 || options.candidate_ids.as_ref().is_some_and(Vec::is_empty) {
        return Ok(empty_search(started, true));
    }
    let restricted = options.candidate_ids.is_some() || !options.filters.is_empty();
    let snapshot = CachedSnapshot::new(c, name, cache_id)?;
    let total = match snapshot.as_ref().and_then(CachedSnapshot::len) {
        Some(len) => len,
        None => count(c, name)?,
    };
    let bytes = total as usize * config.dim * 4;
    if !options.exact && bytes > config.exact_bytes {
        // Released writers maintain their LSH projection, not the native graph.
        if crate::vectors_schema::legacy_lsh(c, name)? {
            return filtered_scan(c, name, &config, query, &options, started);
        }
        return graph_search(
            c,
            name,
            &config,
            query,
            options,
            started,
            snapshot.as_ref().map(|snapshot| (snapshot, total)),
        );
    }
    if restricted {
        return filtered_scan(c, name, &config, query, &options, started);
    }
    let arena = arena_for(c, name, &config, snapshot.as_ref())?;
    let k = options.k.min(arena.ids.len());
    let qnorm = if config.metric == Metric::Cosine {
        norm(query)
    } else {
        1.0
    };
    let mut best = TopK::new(k);
    for (index, id) in arena.ids.iter().enumerate() {
        check_cancel(flag)?;
        let values = &arena.values[index * config.dim..(index + 1) * config.dim];
        best.push(rank_value(config.metric, query, values, qnorm), id);
    }
    let hits = hydrate_hits(c, name, config.metric, query, best.into_sorted(), true)?;
    Ok(Search {
        hits,
        stats: SearchStats {
            exact: true,
            ef: 0,
            visited: arena.ids.len() as u32,
            recall_estimate: Some(1.0),
            saturated: false,
            filter_walk: false,
            millis: ((now() - started) * 1000.0) as f32,
        },
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationPoint {
    pub ef: usize,
    pub recall: f32,
    pub sd: f32,
    pub p95_us: u64,
    pub samples: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub k: usize,
    pub samples: usize,
    pub points: Vec<CalibrationPoint>,
    pub millis: f32,
}

/// The search widths the curve is drawn at.
const LADDER: [usize; 13] = [16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024];

fn calibrate(
    c: &Connection,
    name: &str,
    options: &VectorOptions,
    k: usize,
    samples: usize,
    flag: &AtomicFlag,
    started: f64,
) -> Result<(Calibration, u64)> {
    let Some(config) = effective_config(c, name, options.metric)? else {
        return Err(Error::Missing(format!("vector collection {name:?}")));
    };
    let total = count(c, name)?;
    if total as usize * config.dim * 4 <= config.exact_bytes {
        return Err(Error::Invalid(format!(
            "collection {name:?} is below the exact budget: every answer is already exact"
        )));
    }
    if total as usize <= k {
        return Err(Error::Invalid(format!(
            "collection {name:?} has {total} vectors, fewer than k={k}"
        )));
    }
    let queries = sample_queries(c, name, &config, samples, flag)?;
    let truth = ground_truth(c, name, &config, &queries, k, flag)?;
    let graph = graph_for(c, name, &config, None)?;
    let mut points = Vec::with_capacity(LADDER.len());
    for ef in LADDER {
        let mut recalls = Vec::with_capacity(queries.len());
        let mut timings = Vec::with_capacity(queries.len());
        for (index, query) in queries.iter().enumerate() {
            check_cancel(flag)?;
            let at = now();
            let (candidates, _) = graph_candidates(&graph, name, config.metric, query, ef, k)?;
            let ranked = rank_candidates(c, name, config.metric, query, &candidates, k)?;
            timings.push(((now() - at) * 1_000_000.0) as u64);
            let hits = ranked
                .iter()
                .filter(|(_, id)| truth[index].contains(id))
                .count();
            recalls.push(hits as f32 / k as f32);
        }
        let mean = recalls.iter().sum::<f32>() / recalls.len() as f32;
        let variance = recalls
            .iter()
            .map(|value| (value - mean) * (value - mean))
            .sum::<f32>()
            / recalls.len().max(1) as f32;
        timings.sort_unstable();
        let p95 = timings[(timings.len() * 95 / 100).min(timings.len() - 1)];
        points.push(CalibrationPoint {
            ef,
            recall: mean,
            sd: variance.sqrt(),
            p95_us: p95,
            samples: recalls.len(),
        });
    }
    Ok((
        Calibration {
            k,
            samples: queries.len(),
            points,
            millis: ((now() - started) * 1000.0) as f32,
        },
        total,
    ))
}

fn sample_queries(
    c: &Connection,
    name: &str,
    config: &Config,
    samples: usize,
    flag: &AtomicFlag,
) -> Result<Vec<Vec<f32>>> {
    let mut statement = c.prepare_cached(SAMPLE_QUERY)?;
    let mut queries = Vec::with_capacity(samples);
    let total = count(c, name)? as usize;
    for index in 0..samples {
        check_cancel(flag)?;
        let offset = index * total / samples;
        let bytes: Vec<u8> = statement.query_row(params![name, offset as i64], |row| row.get(0))?;
        queries.push(decode(&bytes)?);
    }
    let _ = config;
    Ok(queries)
}

/// One pass over the values, scoring every sampled query against every row.
fn ground_truth(
    c: &Connection,
    name: &str,
    config: &Config,
    queries: &[Vec<f32>],
    k: usize,
    flag: &AtomicFlag,
) -> Result<Vec<Vec<String>>> {
    let mut best: Vec<Vec<(f32, String)>> = vec![Vec::with_capacity(k + 1); queries.len()];
    let norms: Vec<_> = queries.iter().map(|query| norm(query)).collect();
    let mut statement = c.prepare_cached(GROUND_ROWS)?;
    let mut rows = statement.query([name])?;
    while let Some(row) = rows.next()? {
        check_cancel(flag)?;
        let id: String = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
        let vector = decode(&bytes)?;
        for (index, query) in queries.iter().enumerate() {
            let rank = rank_value(config.metric, query, &vector, norms[index]);
            push_bounded(&mut best[index], k, rank, &id);
        }
    }
    Ok(best
        .into_iter()
        .map(|kept| kept.into_iter().map(|(_, id)| id).collect())
        .collect())
}

fn push_bounded(kept: &mut Vec<(f32, String)>, k: usize, distance: f32, id: &str) {
    let position = kept
        .iter()
        .position(|(other, other_id)| rank_order(distance, id, *other, other_id).is_lt())
        .unwrap_or(kept.len());
    if position < k {
        kept.insert(position, (distance, id.to_owned()));
        kept.truncate(k);
    }
}

fn save_calibration(
    c: &Connection,
    name: &str,
    k: usize,
    points: &[CalibrationPoint],
    count_at: u64,
) -> Result<()> {
    c.execute(CLEAR_CALIBRATION, params![name, k as i64])?;
    let mut statement = c.prepare_cached(SAVE_CALIBRATION)?;
    for point in points {
        statement.execute(params![
            name,
            k as i64,
            point.ef as i64,
            f64::from(point.recall),
            f64::from(point.sd),
            point.p95_us as i64,
            point.samples as i64,
            format!("{CALIBRATION_PREFIX}{}", now() as i64),
            count_at as i64,
        ])?;
    }
    Ok(())
}

/// The smallest width whose lower confidence bound clears the target. Sampling
/// error therefore cannot sell a 0.93 as a 0.95. With no measured curve the
/// caller's target maps onto the analytic ladder instead, and the result says
/// the recall is an estimate of nothing (`recall_estimate: None`).
fn width_for(
    c: &Connection,
    name: &str,
    k: usize,
    target: Option<f32>,
) -> Result<(usize, Option<f32>, bool)> {
    let Some(target) = target else {
        return Ok((search_width(k), None, false));
    };
    let mut statement = c.prepare_cached(CALIBRATION_POINTS)?;
    let mut rows = statement.query(params![name, k as i64, format!("{CALIBRATION_PREFIX}*")])?;
    let mut measured: Vec<(usize, f32, f32, usize)> = Vec::new();
    while let Some(row) = rows.next()? {
        measured.push((
            row.get::<_, i64>(0)? as usize,
            row.get::<_, f64>(1)? as f32,
            row.get::<_, f64>(2)? as f32,
            row.get::<_, i64>(3)? as usize,
        ));
    }
    if measured.is_empty() {
        return Err(Error::Missing(format!(
            "vector calibration: call calibrate(k={k}) on {name:?} first"
        )));
    }
    for (ef, recall, sd, samples) in &measured {
        let bound = recall - 1.96 * sd / (*samples as f32).sqrt();
        if bound >= target {
            return Ok((*ef, Some(*recall), false));
        }
    }
    let (ef, recall, _, _) = *measured.last().expect("the curve is nonempty");
    Ok((ef, Some(recall), true))
}

/// The width a plain `k` asks for. A recall target never lands here: it needs
/// a measured curve, which `width_for` requires.
fn search_width(k: usize) -> usize {
    (k * 8).max(64).min(1024)
}

fn graph_search(
    c: &Connection,
    name: &str,
    config: &Config,
    query: &[f32],
    options: Near,
    started: f64,
    cached: Option<(&CachedSnapshot, u64)>,
) -> Result<Search> {
    let restricted = options.candidate_ids.is_some() || !options.filters.is_empty();
    let mut share = 1.0;
    if restricted {
        let (matched, fraction) = selectivity(c, name, &options)?;
        if matched == 0 {
            return Ok(empty_search(started, false));
        }
        // Scan small or sparse eligible sets, even in a graph-tier collection.
        if fraction < 0.01 || matched as usize * config.dim * 4 <= 4 * 1024 * 1024 {
            return filtered_scan(c, name, config, query, &options, started);
        }
        share = fraction;
    }
    let graph = graph_for(c, name, config, cached)?;
    let (ef, estimate, saturated) = width_for(c, name, options.k, options.recall)?;
    let ef = if restricted {
        ((ef as f64 / share.max(0.01)).round() as usize)
            .min(ef * 8)
            .min(4096)
    } else {
        ef
    };
    let (candidates, visited) =
        graph_candidates(&graph, name, config.metric, query, ef, options.k)?;
    let candidates = if restricted {
        let kept = matching_ids(c, name, &options, &candidates)?;
        let filtered: Vec<String> = candidates
            .into_iter()
            .filter(|id| kept.contains(id))
            .collect();
        if filtered.len() < options.k {
            return filtered_scan(c, name, config, query, &options, started);
        }
        filtered
    } else {
        candidates
    };
    let ranked = rank_candidates(c, name, config.metric, query, &candidates, options.k)?;
    let hits = hydrate_hits(c, name, config.metric, query, ranked, false)?;
    Ok(Search {
        hits,
        stats: SearchStats {
            exact: false,
            ef: ef as u32,
            visited: visited as u32,
            recall_estimate: estimate,
            saturated,
            filter_walk: restricted,
            millis: ((now() - started) * 1000.0) as f32,
        },
    })
}

fn graph_candidates(
    graph: &Mutex<Graph>,
    name: &str,
    metric: Metric,
    query: &[f32],
    ef: usize,
    k: usize,
) -> Result<(Vec<String>, usize)> {
    let coded_query = normalize(metric, query);
    let probe = (k * 16).max(64).min(ef.max(k));
    let mut graph = graph.lock().unwrap_or_else(|error| error.into_inner());
    if graph.live() == 0 {
        return Err(Error::Missing(format!(
            "vector index for {name:?} has no live node; call create_index()"
        )));
    }
    // A graph with a live node always has an entry point: the first insert
    // sets it and a restore derives it from the rows.
    let found = graph
        .search(&coded_query, ef, probe)
        .expect("a live graph has an entry point");
    let visited = graph.last_visited;
    let items = found
        .iter()
        .map(|(_, node)| graph.items[*node as usize].clone())
        .collect::<Vec<String>>();
    Ok((items, visited))
}

fn rank_candidates(
    c: &Connection,
    name: &str,
    metric: Metric,
    query: &[f32],
    candidates: &[String],
    k: usize,
) -> Result<Vec<(f32, String)>> {
    // The answer comes from the float32 values, never from the int8 codes, in
    // one query for the whole candidate set.
    let qnorm = norm(query);
    let mut scored: Vec<(f32, String)> = Vec::with_capacity(candidates.len());
    for chunk in candidates.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT item_id, vector FROM __beaver_vectors__
             WHERE collection COLLATE BINARY=? AND item_id IN ({placeholders})"
        );
        let mut statement = c.prepare(&sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        values.push(&name);
        for id in chunk {
            values.push(id);
        }
        let mut rows = statement.query(values.as_slice())?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let vector = decode(&row.get::<_, Vec<u8>>(1)?)?;
            scored.push((rank_value(metric, query, &vector, qnorm), id));
        }
    }
    scored.sort_by(|a, b| rank_order(a.0, &a.1, b.0, &b.1));
    scored.truncate(k);
    Ok(scored)
}

fn predicate(options: &Near) -> Result<(String, Vec<rusqlite::types::Value>)> {
    use rusqlite::types::Value as SqlValue;
    let mut clauses = vec!["collection COLLATE BINARY=?".to_owned()];
    let mut parameters = Vec::new();
    if let Some(ids) = &options.candidate_ids {
        clauses.push("item_id IN (SELECT value FROM json_each(?))".to_owned());
        parameters.push(SqlValue::Text(serde_json::to_string(ids)?));
    }
    for filter in &options.filters {
        clauses.push(format!(
            "json_extract(metadata, ?) {} ?",
            filter.operator.sql()
        ));
        parameters.push(SqlValue::Text(format!("$.{}", filter.path)));
        parameters.push(crate::docs::sql_value(&filter.value)?);
    }
    Ok((clauses.join(" AND "), parameters))
}

fn value_parameters<'a>(
    name: &'a String,
    parameters: &'a [rusqlite::types::Value],
) -> Vec<&'a dyn rusqlite::ToSql> {
    let mut all: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(parameters.len() + 1);
    all.push(name);
    for parameter in parameters {
        all.push(parameter);
    }
    all
}

fn selectivity(c: &Connection, name: &str, options: &Near) -> Result<(u64, f64)> {
    let (clause, parameters) = predicate(options)?;
    let sql = format!(
        "SELECT count(*) FROM __beaver_vectors__
         WHERE {clause}"
    );
    let owned = name.to_owned();
    let all = value_parameters(&owned, &parameters);
    let matched: i64 = c.query_row(&sql, all.as_slice(), |row| row.get(0))?;
    let total = count(c, name)?.max(1);
    Ok((matched as u64, matched as f64 / total as f64))
}

fn matching_ids(
    c: &Connection,
    name: &str,
    options: &Near,
    candidates: &[String],
) -> Result<std::collections::HashSet<String>> {
    let (clause, parameters) = predicate(options)?;
    let mut kept = std::collections::HashSet::with_capacity(candidates.len());
    for chunk in candidates.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT item_id FROM __beaver_vectors__
             WHERE {clause} AND item_id IN ({placeholders})"
        );
        let mut statement = c.prepare(&sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> =
            Vec::with_capacity(chunk.len() + parameters.len() + 1);
        values.push(&name);
        for parameter in &parameters {
            values.push(parameter);
        }
        for id in chunk {
            values.push(id);
        }
        let mut rows = statement.query(values.as_slice())?;
        while let Some(row) = rows.next()? {
            kept.insert(row.get::<_, String>(0)?);
        }
    }
    Ok(kept)
}

fn empty_search(started: f64, exact: bool) -> Search {
    Search {
        hits: Vec::new(),
        stats: SearchStats {
            exact,
            ef: 0,
            visited: 0,
            recall_estimate: Some(1.0),
            saturated: false,
            filter_walk: false,
            millis: ((now() - started) * 1000.0) as f32,
        },
    }
}

/// Rank only the rows the filter keeps, straight from SQL. This is the exact
/// answer for a selective filter, and the fallback when a walk finds too few.
fn filtered_scan(
    c: &Connection,
    name: &str,
    config: &Config,
    query: &[f32],
    options: &Near,
    started: f64,
) -> Result<Search> {
    let (clause, parameters) = predicate(options)?;
    let sql = format!(
        "SELECT item_id, vector FROM __beaver_vectors__
         WHERE {clause}"
    );
    let mut statement = c.prepare(&sql)?;
    let owned = name.to_owned();
    let all = value_parameters(&owned, &parameters);
    let mut rows = statement.query(all.as_slice())?;
    let mut best: Vec<(f32, String)> = Vec::new();
    let qnorm = norm(query);
    let mut visited = 0u32;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let vector = decode(&row.get::<_, Vec<u8>>(1)?)?;
        if vector.len() != config.dim {
            return Err(Error::Invalid(format!(
                "vector {id:?} has {} dimensions, expected {}",
                vector.len(),
                config.dim
            )));
        }
        visited += 1;
        push_bounded(
            &mut best,
            options.k,
            rank_value(config.metric, query, &vector, qnorm),
            &id,
        );
    }
    let hits = hydrate_hits(c, name, config.metric, query, best, false)?;
    Ok(Search {
        hits,
        stats: SearchStats {
            exact: true,
            ef: 0,
            visited,
            recall_estimate: Some(1.0),
            saturated: false,
            filter_walk: false,
            millis: ((now() - started) * 1000.0) as f32,
        },
    })
}

fn hydrate_hits(
    c: &Connection,
    name: &str,
    metric: Metric,
    query: &[f32],
    ranked: impl IntoIterator<Item = (f32, String)>,
    from_arena: bool,
) -> Result<Vec<Hit>> {
    let mut statement = c.prepare_cached(ROW)?;
    let qnorm = norm(query);
    ranked
        .into_iter()
        .map(|(rank, id)| {
            let (bytes, metadata) = statement.query_row(params![name, id], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get(1)?))
            })?;
            let vector = decode(&bytes)?;
            let (distance, score) = match metric {
                // Keep the native distance calculation of each search tier.
                Metric::Cosine if from_arena => {
                    let unit = normalize(metric, &vector);
                    (1.0 - dot(query, &unit) / qnorm, rank)
                }
                Metric::Cosine => (exact_distance(metric, query, &vector), rank),
                _ => (rank, rank.max(0.0)),
            };
            Ok(Hit {
                id,
                distance,
                vector,
                metadata,
                score,
            })
        })
        .collect()
}

fn count(c: &Connection, name: &str) -> Result<u64> {
    let total: i64 = c.query_row(COUNT, [name], |row| row.get(0))?;
    Ok(total as u64)
}

fn nodes(c: &Connection, name: &str, deleted: bool) -> Result<u64> {
    if !table_exists(c, "__beaver_vector_nodes__")? {
        return Ok(0);
    }
    let values = params![name, if deleted { 1 } else { 0 }];
    let total: i64 = c.query_row(NODES_COUNT, values, |row| row.get(0))?;
    Ok(total as u64)
}

fn table_exists(c: &Connection, name: &str) -> Result<bool> {
    let sql =
        format!("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='{name}' COLLATE NOCASE)");
    Ok(c.query_row(&sql, [], |row| row.get(0))?)
}

/// A collection 2.5 wrote has values but no configuration row. Infer its shape
/// from the first row so the data is readable instead of reported missing, and
/// use the metric the caller opened it with.
fn effective_config(c: &Connection, name: &str, fallback: Metric) -> Result<Option<Config>> {
    if let Some(config) = load_config(c, name)? {
        return Ok(Some(config));
    }
    let Some(dim) = infer_dim(c, name)? else {
        return Ok(None);
    };
    Ok(Some(Config {
        dim,
        metric: fallback,
        m: 16,
        ef_construction: 200,
        seed: seed_of(name),
        next_node: 1,
        exact_bytes: DEFAULT_EXACT_BYTES,
        code_scale: 0.0,
        precision: Precision::I8,
    }))
}

fn infer_dim(c: &Connection, name: &str) -> Result<Option<usize>> {
    if !table_exists(c, "__beaver_vectors__")? {
        return Ok(None);
    }
    let bytes: Option<i64> = c
        .query_row(
            "SELECT length(vector) FROM __beaver_vectors__
             WHERE collection COLLATE BINARY=? LIMIT 1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    match bytes {
        Some(bytes) if bytes > 0 && bytes % 4 == 0 => Ok(Some(bytes as usize / 4)),
        Some(_) => Err(Error::Invalid(format!(
            "collection {name:?} holds a vector whose length is not a multiple of 4"
        ))),
        None => Ok(None),
    }
}

fn insert_config(c: &Connection, name: &str, config: &Config) -> Result<()> {
    let values = params![
        name,
        config.dim as i64,
        config.metric.as_str(),
        config.m as i64,
        config.ef_construction as i64,
        config.seed as i64,
        config.next_node as i64,
        config.exact_bytes as i64,
        f64::from(config.code_scale),
        config.precision.as_str(),
    ];
    c.prepare_cached(CREATE_CONFIG)?.execute(values)?;
    Ok(())
}

fn load_config(c: &Connection, name: &str) -> Result<Option<Config>> {
    if !table_exists(c, "__beaver_vector_config__")? {
        return Ok(None);
    }
    let row = c
        .query_row(CONFIG, [name], |row| {
            let metric: String = row.get(1)?;
            Ok((
                row.get::<_, i64>(0)? as usize,
                metric,
                row.get::<_, i64>(2)? as usize,
                row.get::<_, i64>(3)? as usize,
                row.get::<_, i64>(4)? as u64,
                row.get::<_, i64>(5)? as u64,
                row.get::<_, i64>(6)? as usize,
                row.get::<_, f64>(7)? as f32,
                row.get::<_, String>(8)?,
            ))
        })
        .optional()?;
    let Some((
        dim,
        metric,
        m,
        ef_construction,
        seed,
        next_node,
        exact_bytes,
        code_scale,
        precision,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(Config {
        dim,
        metric: Metric::parse(&metric)?,
        m,
        ef_construction,
        seed,
        next_node,
        exact_bytes,
        code_scale,
        precision: Precision::parse(&precision),
    }))
}

/// A seed that depends only on the name, so a rebuild of the same collection
/// draws the same levels.
fn seed_of(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash | 1
}

fn now() -> f64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
}

// --- the float32 arena -------------------------------------------------------

struct Arena {
    ids: Vec<String>,
    values: Vec<f32>,
    bytes: usize,
}

type Key = (u64, String);
type Version = (i64, u64);

enum Cached {
    Values(Arc<Arena>),
    Graph(Arc<Mutex<Graph>>, u64),
}

struct Cache {
    entries: HashMap<Key, (Cached, usize, Version)>,
    order: VecDeque<Key>,
    total: usize,
}

impl Cache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total: 0,
        }
    }

    fn get_values(&self, key: &Key, current: Version) -> Option<Arc<Arena>> {
        match self.entries.get(key) {
            Some((Cached::Values(arena), _, version)) if *version == current => Some(arena.clone()),
            _ => None,
        }
    }

    fn get_graph(&self, key: &Key, current: Version) -> Option<Arc<Mutex<Graph>>> {
        match self.entries.get(key) {
            Some((Cached::Graph(graph, _), _, version)) if *version == current => {
                Some(graph.clone())
            }
            _ => None,
        }
    }

    fn put_values(
        &mut self,
        key: Key,
        arena: Arena,
        version: Version,
        budget: usize,
    ) -> Arc<Arena> {
        let arena = Arc::new(arena);
        let bytes = arena.bytes;
        self.put(key, Cached::Values(arena.clone()), bytes, version, budget);
        arena
    }

    fn put_graph(
        &mut self,
        key: Key,
        graph: Arc<Mutex<Graph>>,
        version: Version,
        count: u64,
        budget: usize,
    ) -> Arc<Mutex<Graph>> {
        let bytes = {
            let graph = graph.lock().unwrap_or_else(|error| error.into_inner());
            graph.len() * (graph.dim + 4) + graph.len() * 160
        };
        self.put(
            key,
            Cached::Graph(graph.clone(), count),
            bytes,
            version,
            budget,
        );
        graph
    }

    fn put(&mut self, key: Key, value: Cached, bytes: usize, version: Version, budget: usize) {
        self.remove(&key);
        self.total += bytes;
        self.order.push_back(key.clone());
        self.entries.insert(key, (value, bytes, version));
        while self.total > budget {
            // Order and entries are written together, so both pops find theirs.
            let oldest = self
                .order
                .pop_front()
                .expect("the cache order matches its entries");
            let (_, dropped, _) = self
                .entries
                .remove(&oldest)
                .expect("the cache order matches its entries");
            self.total -= dropped;
        }
    }

    fn remove(&mut self, key: &Key) {
        if let Some((_, bytes, _)) = self.entries.remove(key) {
            self.total -= bytes;
            self.order.retain(|entry| entry != key);
        }
    }
}

const CACHE_BUDGET: usize = 256 * 1024 * 1024;
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::new()))
}

fn database_path(c: &Connection) -> Result<String> {
    let path: Option<String> = c
        .query_row(
            "SELECT coalesce(file,'') FROM pragma_database_list WHERE name='main'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(path.unwrap_or_default())
}

pub(crate) fn next_cache_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

struct CachedSnapshot {
    key: Key,
    version: Version,
}

impl CachedSnapshot {
    fn new(c: &Connection, name: &str, connection_id: Option<u64>) -> Result<Option<Self>> {
        // Only database-owned reads cache results. The caller has already
        // opened a read snapshot by querying the collection configuration.
        let Some(id) = connection_id else {
            return Ok(None);
        };
        if database_path(c)?.is_empty() {
            return Ok(None);
        }
        // data_version detects other connections' commits and is comparable
        // only on this connection. total_changes advances for local writes,
        // including writes later rolled back, so they cannot reuse old entries.
        let data_version = c.pragma_query_value(None, "data_version", |row| row.get(0))?;
        Ok(Some(Self {
            key: (id, name.to_owned()),
            version: (data_version, c.total_changes()),
        }))
    }

    fn len(&self) -> Option<u64> {
        let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        match guard.entries.get(&self.key) {
            Some((value, _, version)) if *version == self.version => Some(match value {
                Cached::Values(arena) => arena.ids.len() as u64,
                Cached::Graph(_, count) => *count,
            }),
            _ => None,
        }
    }

    fn arena_bytes(&self) -> usize {
        let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        match guard.entries.get(&self.key) {
            Some((_, bytes, version)) if *version == self.version => *bytes,
            _ => 0,
        }
    }
}

fn arena_for(
    c: &Connection,
    name: &str,
    config: &Config,
    snapshot: Option<&CachedSnapshot>,
) -> Result<Arc<Arena>> {
    if let Some(snapshot) = snapshot {
        let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(arena) = guard.get_values(&snapshot.key, snapshot.version) {
            return Ok(arena);
        }
    }
    let arena = load_rows(c, name, config)?;
    match snapshot {
        Some(snapshot) => {
            let mut guard = cache().lock().unwrap_or_else(|error| error.into_inner());
            Ok(guard.put_values(snapshot.key.clone(), arena, snapshot.version, CACHE_BUDGET))
        }
        None => Ok(Arc::new(arena)),
    }
}

fn load_rows(c: &Connection, name: &str, config: &Config) -> Result<Arena> {
    let mut statement = c.prepare_cached(ITEMS)?;
    let mut rows = statement.query([name])?;
    let mut ids = Vec::new();
    let mut values = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
        if bytes.len() != config.dim * 4 {
            return Err(Error::Invalid(format!(
                "vector {id:?} has {} bytes, expected {}",
                bytes.len(),
                config.dim * 4
            )));
        }
        // Released cosine scores depend on the original magnitude.
        values.extend(decode(&bytes)?);
        ids.push(id);
    }
    let bytes = values.len() * 4 + ids.iter().map(String::len).sum::<usize>();
    Ok(Arena { ids, values, bytes })
}

// --- ranking ----------------------------------------------------------------

fn rank_order(a: f32, a_id: &str, b: f32, b_id: &str) -> Ordering {
    a.total_cmp(&b).then_with(|| a_id.cmp(b_id))
}

/// A bounded heap of the best `k` scores, with the id breaking ties so two
/// runs over the same rows return the same order.
struct TopK<'a> {
    inner: BinaryHeap<Candidate<'a>>,
    k: usize,
}

struct Candidate<'a> {
    distance: f32,
    id: &'a str,
}

impl PartialEq for Candidate<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Candidate<'_> {}

impl PartialOrd for Candidate<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        rank_order(self.distance, self.id, other.distance, other.id)
    }
}

impl<'a> TopK<'a> {
    fn new(k: usize) -> Self {
        Self {
            inner: BinaryHeap::with_capacity(k + 1),
            k,
        }
    }

    fn push(&mut self, distance: f32, id: &'a str) {
        if self.inner.len() < self.k {
            self.inner.push(Candidate { distance, id });
            return;
        }
        let worst = self.inner.peek().expect("heap is nonempty");
        if !rank_order(distance, id, worst.distance, worst.id).is_lt() {
            return;
        }
        self.inner.pop();
        self.inner.push(Candidate { distance, id });
    }

    fn into_sorted(self) -> Vec<(f32, String)> {
        let mut ranked: Vec<Candidate> = self.inner.into_vec();
        ranked.sort_by(|a, b| a.cmp(b));
        ranked
            .into_iter()
            .map(|candidate| (candidate.distance, candidate.id.to_owned()))
            .collect()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "vectors_coverage_tests.rs"]
mod coverage_tests;
