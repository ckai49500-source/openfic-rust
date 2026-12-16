//! 反向探针：Rust 写入表（ensure + add_rows）后供 Python 读取核对。

use openfic_retrieval::{add_rows, ChunkRow};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: probe_write <db_uri> <table_name>");
        std::process::exit(2);
    }
    let db_uri = args[1].clone();
    let table_name = args[2].clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    runtime.block_on(async {
        openfic_retrieval::ensure_table_and_indexes(
            &db_uri,
            &table_name,
            8,
            &[
                "project_id".to_string(),
                "chapter_id".to_string(),
                "volume_id".to_string(),
            ],
            "cosine",
            false,
        )
        .await
        .expect("ensure table");
        let rows = vec![
            ChunkRow {
                chunk_id: "doc1:0".to_string(),
                document_id: "doc1".to_string(),
                chunk_index: 0,
                text: "章节前缀 她推开门屋里没有开灯".to_string(),
                raw_text: "她推开门，屋里没有开灯。".to_string(),
                vector: vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                metadata: "{}".to_string(),
                filterable_values: vec![
                    Some("p1".to_string()),
                    Some("c1".to_string()),
                    Some("v1".to_string()),
                ],
            },
            ChunkRow {
                chunk_id: "doc1:1".to_string(),
                document_id: "doc1".to_string(),
                chunk_index: 1,
                text: "章节前缀 窗帘缝里透进一线光".to_string(),
                raw_text: "窗帘缝里透进一线光。".to_string(),
                vector: vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                metadata: "{}".to_string(),
                filterable_values: vec![
                    Some("p1".to_string()),
                    Some("c2".to_string()),
                    Some("v1".to_string()),
                ],
            },
            ChunkRow {
                chunk_id: "doc2:0".to_string(),
                document_id: "doc2".to_string(),
                chunk_index: 2,
                text: "他站在门口手里的钥匙已经攥得发潮".to_string(),
                raw_text: "他站在门口，手里的钥匙已经攥得发潮。".to_string(),
                vector: vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                metadata: "{}".to_string(),
                filterable_values: vec![
                    Some("p2".to_string()),
                    Some("c3".to_string()),
                    Some("v2".to_string()),
                ],
            },
        ];
        add_rows(&db_uri, &table_name, &rows)
            .await
            .expect("add rows");
        openfic_retrieval::ensure_table_and_indexes(
            &db_uri,
            &table_name,
            8,
            &[
                "project_id".to_string(),
                "chapter_id".to_string(),
                "volume_id".to_string(),
            ],
            "cosine",
            false,
        )
        .await
        .expect("ensure indexes after rows");
        println!("WRITE_OK rows={}", rows.len());
    });
}
