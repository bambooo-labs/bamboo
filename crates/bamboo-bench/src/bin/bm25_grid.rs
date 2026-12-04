// SPDX-License-Identifier: Elastic-2.0
//! `bm25-grid`: rank the tuning questions with every (k1, b) pair of a grid.
//!
//! Uses the engine's own analysis and scoring (`bamboo_index::bm25`) over each
//! question's documents in memory, ties broken by ingest order as the engine
//! does, and writes one rankings file per pair for `score.py --split tune`.
//! Only questions at positions 0, 5, 10, ... are ranked, so held-out questions
//! never influence the chosen parameters.
//!
//! ```text
//! bm25-grid --input corpus_session.jsonl --out-dir grid/ \
//!           --k1 0.6,0.9,1.2,1.5,1.8 --b 0.3,0.5,0.75,0.9
//! ```

use anyhow::{Context, Result};
use bamboo_index::bm25::{idf, query_terms, term_score, Bm25Params, DocTerms};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "bm25-grid", about = "BM25 k1/b grid over the tuning questions")]
struct Args {
    /// Prepared questions (JSONL), as for `bamboo-bench`.
    #[arg(long)]
    input: PathBuf,
    /// Directory for `k1_{k1}_b_{b}.ranks.jsonl` files.
    #[arg(long)]
    out_dir: PathBuf,
    /// Comma-separated k1 values.
    #[arg(long, value_delimiter = ',', default_value = "0.6,0.9,1.2,1.5,1.8,2.1")]
    k1: Vec<f64>,
    /// Comma-separated b values.
    #[arg(long, value_delimiter = ',', default_value = "0.3,0.45,0.6,0.75,0.9")]
    b: Vec<f64>,
    /// Documents kept per ranking.
    #[arg(long, default_value_t = 100)]
    k: usize,
}

#[derive(Deserialize)]
struct Question {
    question_id: String,
    query: String,
    docs: Vec<Doc>,
}

#[derive(Deserialize)]
struct Doc {
    id: String,
    text: String,
}

#[derive(Serialize)]
struct Ranked<'a> {
    question_id: &'a str,
    ranked_ids: Vec<&'a str>,
}

/// One question's analyzed documents: postings per term, lengths and avgdl.
struct Analyzed {
    postings: HashMap<String, Vec<(usize, u32)>>,
    lens: Vec<u32>,
    doc_count: u64,
    avgdl: f64,
}

fn analyze(q: &Question) -> Analyzed {
    let mut postings: HashMap<String, Vec<(usize, u32)>> = HashMap::new();
    let mut lens = vec![0u32; q.docs.len()];
    let (mut doc_count, mut total) = (0u64, 0u64);
    for (i, d) in q.docs.iter().enumerate() {
        if let Some(t) = DocTerms::analyze(&d.text) {
            doc_count += 1;
            total += u64::from(t.len);
            lens[i] = t.len;
            for (term, tf) in t.terms {
                postings.entry(term).or_default().push((i, tf));
            }
        }
    }
    let avgdl = if doc_count == 0 {
        0.0
    } else {
        total as f64 / doc_count as f64
    };
    Analyzed {
        postings,
        lens,
        doc_count,
        avgdl,
    }
}

fn rank(a: &Analyzed, terms: &[String], p: Bm25Params, k: usize) -> Vec<usize> {
    let mut scores: HashMap<usize, f64> = HashMap::new();
    for t in terms {
        let Some(list) = a.postings.get(t) else {
            continue;
        };
        let w = idf(a.doc_count, list.len() as u64);
        for &(doc, tf) in list {
            *scores.entry(doc).or_insert(0.0) += term_score(tf, a.lens[doc], a.avgdl, w, p);
        }
    }
    let mut v: Vec<(usize, f64)> = scores.into_iter().collect();
    v.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
    v.truncate(k);
    v.into_iter().map(|(d, _)| d).collect()
}

fn main() -> Result<()> {
    let args = Args::parse();
    let (questions, pairs) = run(&args)?;
    println!(
        "{questions} tuning questions, {pairs} pairs written to {}",
        args.out_dir.display()
    );
    Ok(())
}

/// Rank every tuning question for every pair; returns (questions, pairs).
fn run(args: &Args) -> Result<(usize, usize)> {
    let file = std::fs::File::open(&args.input)
        .with_context(|| format!("opening {}", args.input.display()))?;
    let mut tuning = Vec::new();
    for (pos, line) in std::io::BufReader::new(file).lines().enumerate() {
        let line = line?;
        if pos % 5 == 0 && !line.trim().is_empty() {
            tuning.push(serde_json::from_str::<Question>(&line)?);
        }
    }
    let analyzed: Vec<(Analyzed, Vec<String>)> = tuning
        .iter()
        .map(|q| (analyze(q), query_terms(&q.query)))
        .collect();
    std::fs::create_dir_all(&args.out_dir)?;
    for &k1 in &args.k1 {
        for &b in &args.b {
            let p = Bm25Params { k1, b };
            let path = args.out_dir.join(format!("k1_{k1}_b_{b}.ranks.jsonl"));
            let mut out = BufWriter::new(std::fs::File::create(&path)?);
            for (q, (a, terms)) in tuning.iter().zip(&analyzed) {
                let ranked_ids = rank(a, terms, p, args.k)
                    .into_iter()
                    .map(|d| q.docs[d].id.as_str())
                    .collect();
                let row = Ranked {
                    question_id: &q.question_id,
                    ranked_ids,
                };
                serde_json::to_writer(&mut out, &row)?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
    }
    Ok((tuning.len(), args.k1.len() * args.b.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str, query: &str, docs: &[&str]) -> String {
        serde_json::json!({
            "question_id": id,
            "query": query,
            "docs": docs.iter().enumerate()
                .map(|(i, t)| serde_json::json!({"id": format!("{id}-d{i}"), "text": t}))
                .collect::<Vec<_>>(),
        })
        .to_string()
    }

    #[test]
    fn ranks_with_engine_analysis_and_ties_in_ingest_order() {
        let q = Question {
            question_id: "q".into(),
            query: "Which deployments failed?".into(),
            docs: [
                "the cat sat",
                "deploy failed",
                "we deployed it",
                "the of and",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| Doc {
                id: format!("d{i}"),
                text: t.to_string(),
            })
            .collect(),
        };
        let a = analyze(&q);
        assert_eq!(a.doc_count, 3, "a stopword-only document is not indexed");
        let terms = query_terms(&q.query);
        let p = Bm25Params::default();
        // Stemming matches `deployments` to `deploy` and `deployed`.
        assert_eq!(rank(&a, &terms, p, 10), vec![1, 2]);
        assert_eq!(rank(&a, &terms, p, 1), vec![1]);
        assert!(rank(&a, &["zebra".to_string()], p, 10).is_empty());
        // Equal scores keep ingest order.
        let tie = analyze(&Question {
            question_id: "t".into(),
            query: String::new(),
            docs: vec![
                Doc {
                    id: "a".into(),
                    text: "alpha".into(),
                },
                Doc {
                    id: "b".into(),
                    text: "alpha".into(),
                },
            ],
        });
        assert_eq!(rank(&tie, &["alpha".to_string()], p, 10), vec![0, 1]);
    }

    #[test]
    fn writes_one_file_per_pair_for_tuning_questions_only() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("corpus.jsonl");
        let lines: Vec<String> = (0..7)
            .map(|i| question(&format!("q{i}"), "timeout", &["timeout raised", "other"]))
            .collect();
        std::fs::write(&input, lines.join("\n") + "\n").unwrap();
        let args = Args {
            input,
            out_dir: dir.path().join("grid"),
            k1: vec![0.6, 1.2],
            b: vec![0.75],
            k: 5,
        };
        assert_eq!(run(&args).unwrap(), (2, 2));
        let out = std::fs::read_to_string(args.out_dir.join("k1_0.6_b_0.75.ranks.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ids: Vec<&str> = rows
            .iter()
            .map(|r| r["question_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["q0", "q5"], "positions 0 and 5 only");
        assert_eq!(rows[0]["ranked_ids"], serde_json::json!(["q0-d0"]));
        assert!(args.out_dir.join("k1_1.2_b_0.75.ranks.jsonl").exists());
        let missing = Args {
            input: dir.path().join("missing.jsonl"),
            ..args
        };
        assert!(run(&missing).is_err());
    }
}
