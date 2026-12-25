//! How often a search finds the passage a question was written from, with and
//! without the reranker. Private questions stay in a file outside the repo.
//!
//! cargo run -p rag --example search_bench -- agent.toml ${agent_home}\data questions.json [unanswerable.txt [found.json]]
//!
//! questions.json: [{"q": question, "key": path, "text": passage}, …]
//! found.json gets the passages found for each question, for judging them.

use std::time::Instant;

use rag::{RagConfig, RagService, SearchOpts, Source, index};

#[derive(serde::Deserialize)]
struct Question {
    q: String,
    key: String,
    text: String,
}

/// Percentage found among the first k, and the mean of 1/rank.
fn line(name: &str, ranks: &[Option<usize>]) {
    let at = |k: usize| 100.0 * ranks.iter().filter(|r| r.is_some_and(|r| r < k)).count() as f64 / ranks.len() as f64;
    let mrr = ranks.iter().map(|r| r.map_or(0.0, |r| 1.0 / (r + 1) as f64)).sum::<f64>() / ranks.len() as f64;
    println!("{name:<24} top1 {:>5.1}  top3 {:>5.1}  top6 {:>5.1}  top12 {:>5.1}  mrr {mrr:.3}", at(1), at(3), at(6), at(12));
}

fn quantiles(name: &str, mut v: Vec<f32>) {
    v.sort_by(f32::total_cmp);
    let q = |p: f64| v.get(((v.len() - 1) as f64 * p) as usize).copied().unwrap_or(f32::NAN);
    println!("{name:<34} p5 {:.3}  p10 {:.3}  p25 {:.3}  p50 {:.3}  p75 {:.3}  p90 {:.3}  p95 {:.3}", q(0.05), q(0.1), q(0.25), q(0.5), q(0.75), q(0.9), q(0.95));
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let cfg: toml::Table = std::fs::read_to_string(&a[0])?.parse()?;
    let cfg: RagConfig = cfg["rag"].clone().try_into()?;
    let svc = RagService::open(&cfg, a[1].as_ref())?;
    let qs: Vec<Question> = serde_json::from_str(&std::fs::read_to_string(&a[2])?)?;
    let o = SearchOpts { source: Some(Source::File), limit: 15, ..Default::default() };
    let depths = [0, 10, 20, 30, 40, 60];
    let (mut doc, mut passage) = (vec![vec![]; depths.len()], vec![vec![]; depths.len()]);
    let (mut cos_best, mut rel_best, mut t_find, mut t_rank) = (vec![], vec![], vec![], vec![]);
    let reranker = svc.reranker.as_ref();
    if let Some(r) = reranker {
        r.ready().await.map_err(anyhow::Error::msg)?;
    }
    svc.embedder.query("warm up").await.map_err(anyhow::Error::msg)?;
    let find = async |q: &str| -> anyhow::Result<(Vec<index::Row>, Vec<f32>, [f64; 2])> {
        let t = Instant::now();
        let v = svc.embedder.query(q).await.map_err(anyhow::Error::msg)?;
        let rows = svc.index.candidates(q, Some(&v), &o)?;
        let found = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let texts: Vec<String> = rows.iter().take(60).map(|x| format!("{}\n{}", x.hit.title, x.hit.text)).collect();
        let s = match reranker {
            Some(r) => r.scores(q, &texts).await.map_err(anyhow::Error::msg)?,
            None => vec![],
        };
        Ok((rows, s, [found, t.elapsed().as_secs_f64()]))
    };
    let mut dump = vec![];
    for q in &qs {
        let (found, scores, t) = find(&q.q).await?;
        if a.len() > 4 {
            let rows: Vec<_> = found.iter().take(60).enumerate().map(|(i, r)| serde_json::json!({"key": r.hit.key, "title": r.hit.title, "text": r.hit.text, "score": scores.get(i)})).collect();
            dump.push(serde_json::json!({"q": q.q, "rows": rows}));
        }
        t_find.push(t[0] as f32);
        t_rank.push(t[1] as f32);
        for (i, &n) in depths.iter().enumerate() {
            let mut rows = found.clone();
            for (r, s) in rows.iter_mut().zip(scores.iter().take(n)) {
                r.hit.relevance = Some(*s);
            }
            rows.sort_by(|a, b| b.hit.relevance.unwrap_or(f32::MIN).total_cmp(&a.hit.relevance.unwrap_or(f32::MIN)));
            let hits = index::pick(rows, 15);
            if i == 0 {
                cos_best.push(hits.iter().take(6).filter_map(|h| h.cosine).fold(0.0, f32::max));
            } else if n == 40 {
                rel_best.extend(hits.first().and_then(|h| h.relevance));
            }
            doc[i].push(hits.iter().position(|h| h.key == q.key || h.copies.contains(&q.key)));
            passage[i].push(hits.iter().position(|h| h.text == q.text || h.copies.contains(&q.key)));
            if reranker.is_none() {
                break;
            }
        }
    }
    if let Some(p) = a.get(4) {
        std::fs::write(p, serde_json::to_string(&dump)?)?;
    }
    println!("{} questions", qs.len());
    for (what, ranks) in [("document", &doc), ("passage", &passage)] {
        for (n, r) in depths.iter().zip(ranks).filter(|(_, r)| !r.is_empty()) {
            line(&format!("{what}, reranked {n}"), r);
        }
    }
    quantiles("seconds: search", t_find);
    quantiles("seconds: reranking 60", t_rank);
    quantiles("best similarity, answerable", cos_best);
    if !rel_best.is_empty() {
        quantiles("best relevance, answerable", rel_best);
    }
    if let Some(p) = a.get(3) {
        let (mut cos, mut rel) = (vec![], vec![]);
        for q in std::fs::read_to_string(p)?.lines().filter(|l| !l.trim().is_empty()) {
            let (rows, s, _) = find(q).await?;
            cos.push(rows.iter().take(6).filter_map(|r| r.hit.cosine).fold(0.0, f32::max));
            rel.push(s.iter().take(40).copied().fold(f32::MIN, f32::max));
        }
        quantiles("best similarity, no answer", cos);
        if reranker.is_some() {
            quantiles("best relevance, no answer", rel);
        }
    }
    Ok(())
}
