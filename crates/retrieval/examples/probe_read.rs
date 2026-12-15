//! 最小双读探针：对 Python 写入的 LanceDB 表做向量/FTS/过滤搜索并打印结果。
//!
//! 用法: cargo run -p openfic-retrieval --example probe_read -- <db_uri> <table_name>

use openfic_retrieval::{search, SearchMode, SearchRequest};

fn print_hits(label: &str, hits: &[openfic_retrieval::SearchHit]) {
    println!("{label}: {} hits", hits.len());
    for hit in hits {
        println!(
            "  {} doc={} idx={} score={:.6} vector={:?} bm25={:?} matched={} text={:?}",
            hit.chunk_id,
            hit.document_id,
            hit.chunk_index,
            hit.score,
            hit.vector_score,
            hit.bm25_score,
            hit.matched_by,
            hit.text
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: probe_read <db_uri> <table_name>");
        std::process::exit(2);
    }
    let db_uri = args[1].clone();
    let table_name = args[2].clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    runtime.block_on(async {
        let vector_req = SearchRequest {
            query_text: String::new(),
            query_vector: vec![0.9, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            mode: SearchMode::Vector,
            vector_top_k: 20,
            bm25_top_k: 20,
            limit: 2,
            rrf_k: 60,
            rrf_alpha: 0.7,
            distance_metric: "cosine".to_string(),
            where_clause: None,
            ef_search: None,
        };
        let hits = search(&db_uri, &table_name, &vector_req)
            .await
            .expect("vector search");
        print_hits("VECTOR", &hits);

        let fts_req = SearchRequest {
            query_text: "推开门".to_string(),
            mode: SearchMode::Bm25,
            limit: 2,
            ..vector_req.clone()
        };
        let hits = search(&db_uri, &table_name, &fts_req)
            .await
            .expect("fts search");
        print_hits("FTS", &hits);

        let filter_req = SearchRequest {
            where_clause: Some("project_id = 'p1'".to_string()),
            limit: 5,
            ..vector_req.clone()
        };
        let hits = search(&db_uri, &table_name, &filter_req)
            .await
            .expect("filtered search");
        print_hits("FILTER", &hits);
        println!("PROBE_OK");
    });
}
