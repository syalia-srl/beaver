use crate::{Database, Error, Result, Session, check_cancel, operation::Owner};
use rusqlite::{Connection, OptionalExtension, params};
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorItem {
    pub id: String,
    pub vector: Vec<f32>,
    pub metadata: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub id: String,
    pub distance: f32,
    pub metadata: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchStats {
    pub exact: bool,
    pub ef: u32,
    pub visited: u32,
    pub recall_estimate: Option<f32>,
    pub saturated: bool,
    pub millis: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    pub hits: Vec<Hit>,
    pub stats: SearchStats,
}

#[derive(Debug, Clone, Copy)]
pub struct Near {
    pub k: usize,
    pub recall: Option<f32>,
    pub exact: bool,
}

impl Near {
    pub fn k(k: usize) -> Self {
        Self {
            k,
            recall: None,
            exact: false,
        }
    }

    pub fn recall(k: usize, recall: f32) -> Self {
        Self {
            k,
            recall: Some(recall),
            exact: false,
        }
    }

    pub fn exact(k: usize) -> Self {
        Self {
            k,
            recall: None,
            exact: true,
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
const CONFIG: &str = "SELECT dim, metric, m, ef_construction, seed, next_node, exact_bytes
                      FROM __beaver_vector_config__ WHERE collection COLLATE BINARY=?";
const CREATE_CONFIG: &str = "INSERT INTO __beaver_vector_config__
                      (collection, dim, metric, m, ef_construction, seed, next_node, exact_bytes)
                      VALUES (?,?,?,?,?,?,?,?)";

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
        self.operate(true, move |c, name, _| {
            write_vector(c, name, &options, &id, &vector, metadata.as_deref())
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
            })
        })
        .await
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let wanted = id.to_owned();
        self.operate(true, move |c, name, _| {
            if c.execute(
                "DELETE FROM __beaver_vectors__
                 WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?",
                params![name, wanted],
            )? == 0
            {
                return Err(Error::Missing(wanted));
            }
            forget(c, name);
            Ok(())
        })
        .await
    }

    pub async fn contains(&self, id: &str) -> Result<bool> {
        let wanted = id.to_owned();
        self.operate(false, move |c, name, _| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM __beaver_vectors__
                 WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?)",
                params![name, wanted],
                |row| row.get(0),
            )?)
        })
        .await
    }

    pub async fn count(&self) -> Result<u64> {
        self.operate(false, |c, name, _| count(c, name)).await
    }

    pub async fn clear(&self) -> Result<()> {
        self.operate(true, |c, name, _| {
            c.execute(
                "DELETE FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?",
                [name],
            )?;
            if count(c, name)? != 0 {
                return Err(Error::Invalid("vector clear left rows behind".into()));
            }
            forget(c, name);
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
        let options_copy = options;
        let fallback = self.options.metric;
        self.operate(false, move |c, name, flag| {
            search(c, name, &query, options_copy, fallback, flag, started)
        })
        .await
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
        self.operate(false, move |c, _, _| {
            let config = effective_config(c, &name, fallback)?;
            let (count, indexed, tombstones, arena) = match &config {
                Some(config) => (
                    count(c, &name)?,
                    nodes(c, &name, false)?,
                    nodes(c, &name, true)?,
                    arena_bytes(c, &name, config)?,
                ),
                None => (0, 0, 0, 0),
            };
            let bytes = config
                .as_ref()
                .map(|config| count as usize * config.dim * 4)
                .unwrap_or(0);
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
                legacy_lsh: crate::vectors_schema::legacy_lsh(c)?,
                arena_bytes: arena,
            })
        })
        .await
    }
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

fn score(metric: Metric, query: &[f32], values: &[f32], qnorm: f32) -> f32 {
    match metric {
        Metric::Euclid => {
            let mut sum = 0.0;
            for (q, v) in query.iter().zip(values) {
                let d = q - v;
                sum += d * d;
            }
            sum.sqrt()
        }
        // The arena already holds unit vectors, so the cosine is the dot.
        Metric::Cosine => 1.0 - dot(query, values) / qnorm,
        Metric::InnerProduct => -dot(query, values),
    }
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
            insert_config(
                c,
                name,
                &Config {
                    dim: vector.len(),
                    metric: options.metric,
                    m: options.m,
                    ef_construction: options.ef_construction,
                    seed: seed_of(name),
                    next_node: 1,
                    exact_bytes: options.exact_bytes,
                },
            )?;
        }
    }
    if c.prepare_cached(INSERT)?
        .execute(params![name, id, encode(vector), metadata])?
        != 1
    {
        return Err(Error::Invalid("vector was not stored".into()));
    }
    forget(c, name);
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
) -> Result<Search> {
    let Some(config) = effective_config(c, name, fallback)? else {
        return Err(Error::Missing(format!("vector collection {name:?}")));
    };
    if query.len() != config.dim {
        return Err(Error::Invalid(format!(
            "collection {name:?} holds {} dimensions, got a query of {}",
            config.dim,
            query.len()
        )));
    }
    validate(query, config.metric)?;
    let total = count(c, name)?;
    let bytes = total as usize * config.dim * 4;
    if !options.exact && bytes > config.exact_bytes {
        return Err(Error::Missing(
            "vector index: the collection is above the exact budget, call create_index()".into(),
        ));
    }
    let arena = arena_for(c, name, &config)?;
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
        best.push(score(config.metric, query, values, qnorm), id);
    }
    let mut ranked = best.into_sorted();
    let ids: Vec<String> = ranked.iter().map(|(_, id)| id.clone()).collect();
    let mut metadata = metadata_for(c, name, &ids)?;
    let mut hits = Vec::with_capacity(ranked.len());
    for (index, (distance, id)) in ranked.drain(..).enumerate() {
        hits.push(Hit {
            id,
            distance,
            metadata: metadata[index].take(),
        });
    }
    Ok(Search {
        hits,
        stats: SearchStats {
            exact: true,
            ef: 0,
            visited: arena.ids.len() as u32,
            recall_estimate: None,
            saturated: false,
            millis: ((now() - started) * 1000.0) as f32,
        },
    })
}

fn metadata_for(c: &Connection, name: &str, ids: &[String]) -> Result<Vec<Option<String>>> {
    let mut found = Vec::with_capacity(ids.len());
    let mut statement = c.prepare_cached(
        "SELECT metadata FROM __beaver_vectors__
         WHERE collection COLLATE BINARY=? AND item_id COLLATE BINARY=?",
    )?;
    for id in ids {
        let metadata: Option<String> = statement
            .query_row(params![name, id], |row| row.get(0))
            .optional()?
            .flatten();
        found.push(metadata);
    }
    Ok(found)
}

fn count(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_vectors__ WHERE collection COLLATE BINARY=?",
        [name],
        |row| row.get::<_, i64>(0),
    )? as u64)
}

fn nodes(c: &Connection, name: &str, deleted: bool) -> Result<u64> {
    if !table_exists(c, "__beaver_vector_nodes__")? {
        return Ok(0);
    }
    Ok(c.query_row(
        "SELECT count(*) FROM __beaver_vector_nodes__
         WHERE collection COLLATE BINARY=? AND deleted=?",
        params![name, if deleted { 1 } else { 0 }],
        |row| row.get::<_, i64>(0),
    )? as u64)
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
    c.prepare_cached(CREATE_CONFIG)?.execute(params![
        name,
        config.dim as i64,
        config.metric.as_str(),
        config.m as i64,
        config.ef_construction as i64,
        config.seed as i64,
        config.next_node as i64,
        config.exact_bytes as i64,
    ])?;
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
            ))
        })
        .optional()?;
    let Some((dim, metric, m, ef_construction, seed, next_node, exact_bytes)) = row else {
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
    version: i64,
}

type Key = (String, String);

struct Cache {
    entries: HashMap<Key, Arc<Arena>>,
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

    fn get(&self, key: &Key, current: i64) -> Option<Arc<Arena>> {
        self.entries
            .get(key)
            .filter(|arena| arena.version == current)
            .cloned()
    }

    fn put(&mut self, key: Key, arena: Arena, budget: usize) -> Arc<Arena> {
        self.remove(&key);
        self.total += arena.bytes;
        self.order.push_back(key.clone());
        let arena = Arc::new(arena);
        self.entries.insert(key, arena.clone());
        while self.total > budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(dropped) = self.entries.remove(&oldest) {
                self.total -= dropped.bytes;
            }
        }
        arena
    }

    fn remove(&mut self, key: &Key) {
        if let Some(dropped) = self.entries.remove(key) {
            self.total -= dropped.bytes;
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
    let mut statement = c.prepare_cached("PRAGMA database_list")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let schema: String = row.get(1)?;
        if schema == "main" {
            return Ok(row.get::<_, Option<String>>(2)?.unwrap_or_default());
        }
    }
    Ok(String::new())
}

fn data_version(c: &Connection) -> Result<i64> {
    Ok(c.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

/// Drop a collection's arena after a write. The graph tier keeps its own cache
/// in a later slice; at this stage the values are all there is.
fn forget(c: &Connection, name: &str) {
    if let Ok(path) = database_path(c) {
        if !path.is_empty() {
            cache()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&(path, name.to_owned()));
        }
    }
}

fn arena_bytes(c: &Connection, name: &str, _config: &Config) -> Result<usize> {
    let path = database_path(c)?;
    if path.is_empty() {
        return Ok(0);
    }
    let version = data_version(c)?;
    let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
    Ok(guard
        .get(&(path, name.to_owned()), version)
        .map(|arena| arena.bytes)
        .unwrap_or(0))
}

fn arena_for(c: &Connection, name: &str, config: &Config) -> Result<Arc<Arena>> {
    let path = database_path(c)?;
    if path.is_empty() {
        // An in-memory database has no stable identity to key a process-wide
        // cache by, so it scans straight from the rows.
        return Ok(Arc::new(load_rows(c, name, config, 0)?));
    }
    let version = data_version(c)?;
    let key = (path, name.to_owned());
    {
        let guard = cache().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(arena) = guard.get(&key, version) {
            return Ok(arena);
        }
    }
    let arena = load_rows(c, name, config, version)?;
    let mut guard = cache().lock().unwrap_or_else(|error| error.into_inner());
    Ok(guard.put(key, arena, CACHE_BUDGET))
}

fn load_rows(c: &Connection, name: &str, config: &Config, version: i64) -> Result<Arena> {
    let mut statement = c.prepare_cached(
        "SELECT item_id, vector FROM __beaver_vectors__
         WHERE collection COLLATE BINARY=? ORDER BY item_id",
    )?;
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
        let mut vector = decode(&bytes)?;
        if config.metric == Metric::Cosine {
            let length = norm(&vector);
            if length > 1e-10 {
                for value in &mut vector {
                    *value /= length;
                }
            }
        }
        values.extend_from_slice(&vector);
        ids.push(id);
    }
    let bytes = values.len() * 4 + ids.iter().map(String::len).sum::<usize>();
    Ok(Arena {
        ids,
        values,
        bytes,
        version,
    })
}

// --- ranking ----------------------------------------------------------------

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
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| self.id.cmp(other.id))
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
        if self.k == 0 {
            return;
        }
        let candidate = Candidate { distance, id };
        if self.inner.len() < self.k {
            self.inner.push(candidate);
            return;
        }
        let worst = self.inner.peek().expect("heap is nonempty");
        if candidate.cmp(worst) == Ordering::Less {
            self.inner.pop();
            self.inner.push(candidate);
        }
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
