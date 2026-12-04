// SPDX-License-Identifier: Elastic-2.0
//! Where the `VI/` index starts to pay off: `memory.vector` latency with an
//! exact scan and with the index, at growing store sizes, on the storage
//! given by `BAMBOO_STORAGE_URL` (default: a temporary local folder).
//!
//! ```text
//! cargo run --release -p bamboo-engine --example ivf_crossover -- 768 5000 20000 50000
//! ```
//!
//! Arguments: dimensions, then store sizes. Vectors are synthetic (noisy
//! points around 200 random directions), so this measures speed and the
//! share of the exact top 10 found, not answer quality.

use bamboo_core::config::BambooConfig;
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Error = Box<dyn std::error::Error>;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
    }
}

fn point(rng: &mut Rng, dirs: &[Vec<f32>]) -> Vec<f32> {
    let d = &dirs[(rng.next().abs() * dirs.len() as f32) as usize % dirs.len()];
    d.iter().map(|x| x + 0.6 * rng.next()).collect()
}

fn vecv(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

async fn open(cfg: &BambooConfig) -> Result<Engine, Error> {
    let backend = bamboo_storage::backend::build_object_store(&cfg.storage)?;
    bamboo_storage::lease::ensure_catalog(&backend.store, &cfg.engine.partitions).await?;
    Ok(Engine::open_writers(
        backend.store,
        cfg,
        None,
        WriterIdentity {
            holder: "bench".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(30),
        },
        &cfg.engine.partitions,
    )
    .await?)
}

async fn query(e: &Engine, q: &[f32]) -> Result<(Vec<String>, Duration), Error> {
    let mut params = BTreeMap::new();
    params.insert("q".to_string(), vecv(q));
    let t = Instant::now();
    let r = e
        .execute(
            &ScopeSet::new("bench"),
            QueryRequest {
                query: "CALL memory.vector($q, 10) YIELD id RETURN id".into(),
                params,
                ..QueryRequest::default()
            },
        )
        .await?;
    let took = t.elapsed();
    Ok((
        r.rows
            .iter()
            .map(|row| row[0].as_str().unwrap_or_default().to_string())
            .collect(),
        took,
    ))
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args: Vec<usize> = std::env::args()
        .skip(1)
        .map(|a| a.parse())
        .collect::<Result<_, _>>()?;
    let (dims, sizes) = match args.split_first() {
        Some((d, s)) if !s.is_empty() => (*d, s.to_vec()),
        _ => (768, vec![2_000, 5_000, 10_000, 20_000, 50_000]),
    };
    let dir = tempfile::tempdir()?;
    let url = std::env::var("BAMBOO_STORAGE_URL")
        .unwrap_or_else(|_| format!("file://{}", dir.path().display()));
    let mut cfg = BambooConfig::from_toml_str(&format!("[storage]\nurl = '{url}'\n"))?;
    cfg.engine.default_vec_dims = dims;
    cfg.engine.limits.max_scanned_keys = u64::MAX;
    cfg.engine.limits.timeout_ms = 600_000;
    let mut exact_cfg = cfg.clone();
    exact_cfg.engine.vector_index.enabled = false;

    let mut rng = Rng(42);
    let dirs: Vec<Vec<f32>> = (0..200)
        .map(|_| (0..dims).map(|_| rng.next()).collect())
        .collect();
    let queries: Vec<Vec<f32>> = (0..30).map(|_| point(&mut rng, &dirs)).collect();
    println!(
        "storage: {}",
        if url.starts_with("file://") {
            "local disk"
        } else {
            &url
        }
    );
    println!("dims  vectors  nlist  nprobe  exact_ms  index_ms  speedup  recall@10");
    let mut stored = 0usize;
    for n in sizes {
        // Grow the store to n vectors.
        let e = open(&exact_cfg).await?;
        while stored < n {
            let rows: Vec<Value> = (0..(n - stored).min(500))
                .map(|_| {
                    let mut m = BTreeMap::new();
                    m.insert("v".to_string(), vecv(&point(&mut rng, &dirs)));
                    Value::Map(m)
                })
                .collect();
            stored += rows.len();
            let mut params = BTreeMap::new();
            params.insert("rows".to_string(), Value::List(rows));
            e.execute(
                &ScopeSet::new("bench"),
                QueryRequest {
                    query: "UNWIND $rows AS r CREATE (:Fact {text: 'x', embedding: r.v})".into(),
                    params,
                    ..QueryRequest::default()
                },
            )
            .await?;
        }
        // Exact, warm: one untimed pass, then the timed one.
        let mut exact = Vec::new();
        let mut times = Vec::new();
        for q in &queries {
            query(&e, q).await?;
        }
        for q in &queries {
            let (ids, t) = query(&e, q).await?;
            exact.push(ids.into_iter().collect::<HashSet<_>>());
            times.push(t);
        }
        let exact_ms = median(times).as_secs_f64() * 1e3;
        e.close().await?;

        // With the index.
        let e = Arc::new(open(&cfg).await?);
        let report = e.maintain_vector_index(true).await?;
        let nlist = report.first().map(|r| r.nlist).unwrap_or(0) as usize;
        let mut times = Vec::new();
        let (mut found, mut total) = (0, 0);
        for q in &queries {
            query(&e, q).await?;
        }
        for (q, want) in queries.iter().zip(&exact) {
            let (ids, t) = query(&e, q).await?;
            total += want.len();
            found += ids.iter().filter(|i| want.contains(*i)).count();
            times.push(t);
        }
        let index_ms = median(times).as_secs_f64() * 1e3;
        e.close().await?;
        println!(
            "{dims:>4}  {n:>7}  {nlist:>5}  {:>6}  {exact_ms:>8.1}  {index_ms:>8.1}  {:>6.1}x  {:>9.3}",
            bamboo_index::ivf::default_nprobe(nlist),
            exact_ms / index_ms,
            found as f64 / total as f64,
        );
    }
    Ok(())
}
