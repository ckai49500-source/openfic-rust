//! OpenFic 检索内核（Phase 2）：与主仓 Python `lancedb 0.33.0`（Lance 9）双读互操作。
//!
//! 约定：嵌入与重排仍由 Python 提供（见 docs/rust-migration-roadmap.md §3.4）；
//! 本 crate 只负责已向量化行的写入、向量/FTS 检索、过滤与 RRF 融合。
//! 表结构与索引参数必须与主仓 `build_chunk_table_schema` / `DEFAULT_FTS_INDEX_PARAMS` 一致。

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::types::Float32Type;
use arrow_array::{
    Array, FixedSizeListArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lance_index::scalar::FullTextSearchQuery;
use lancedb::index::scalar::{BTreeIndexBuilder, FtsIndexBuilder};
use lancedb::index::vector::IvfHnswSqIndexBuilder;

use lancedb::query::{ExecutableQuery, QueryBase};
use lancedb::{DistanceType, Error as LanceError};

/// 主仓默认章节 FTS 参数（ngram 2–2，关闭词干/停用词/ASCII folding，lower_case 开启）。
pub const DEFAULT_FTS_BASE_TOKENIZER: &str = "ngram";
pub const DEFAULT_FTS_LANGUAGE: &str = "English";
pub const DEFAULT_FTS_MAX_TOKEN_LENGTH: u32 = 40;
pub const DEFAULT_FTS_NGRAM_MIN: u32 = 2;
pub const DEFAULT_FTS_NGRAM_MAX: u32 = 2;

/// 一行已向量化的分块（与主仓 `_build_chunk_row` 字段一一对应）。
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkRow {
    pub chunk_id: String,
    pub document_id: String,
    pub chunk_index: i32,
    pub text: String,
    pub raw_text: String,
    pub vector: Vec<f32>,
    pub metadata: String,
    /// 可过滤字段值（project_id/chapter_id/volume_id 等），顺序与 contract 一致。
    pub filterable_values: Vec<Option<String>>,
}

/// 检索请求：query_vector 由 Python 侧 embedding 提供。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    pub query_text: String,
    pub query_vector: Vec<f32>,
    pub mode: SearchMode,
    pub vector_top_k: usize,
    pub bm25_top_k: usize,
    pub limit: usize,
    pub rrf_k: i64,
    pub rrf_alpha: f64,
    pub distance_metric: String,
    pub where_clause: Option<String>,
    pub ef_search: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Vector,
    Bm25,
    Hybrid,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query_text: String::new(),
            query_vector: Vec::new(),
            mode: SearchMode::Hybrid,
            vector_top_k: 20,
            bm25_top_k: 20,
            limit: 10,
            rrf_k: 60,
            rrf_alpha: 0.7,
            distance_metric: "cosine".to_string(),
            where_clause: None,
            ef_search: None,
        }
    }
}

/// 与主仓 `ChunkSearchResult` 对应的结果行（分数口径与 `ranking.py` 一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub document_id: String,
    pub chunk_id: String,
    pub chunk_index: i32,
    pub text: String,
    pub metadata: String,
    pub score: f64,
    pub vector_score: Option<f64>,
    pub bm25_score: Option<f64>,
    pub rrf_score: Option<f64>,
    pub matched_by: String,
}

fn parse_distance(metric: &str) -> Result<DistanceType, LanceError> {
    match metric.to_ascii_lowercase().as_str() {
        "l2" => Ok(DistanceType::L2),
        "cosine" => Ok(DistanceType::Cosine),
        "dot" => Ok(DistanceType::Dot),
        // shortcut: Python 侧 Literal["l2","cosine","dot"]，未知值直接拒绝而非静默改写，升级门禁时再放宽
        other => Err(LanceError::InvalidInput {
            message: format!("unsupported distance_metric: {other}"),
        }),
    }
}

/// 与主仓 `build_chunk_table_schema` 一致的 Arrow schema。
pub fn chunk_table_schema(dimensions: usize, filterable_fields: &[String]) -> Arc<Schema> {
    let mut fields = vec![
        Field::new("chunk_id", DataType::Utf8, true),
        Field::new("document_id", DataType::Utf8, true),
        Field::new("chunk_index", DataType::Int32, true),
        Field::new("text", DataType::Utf8, true),
        Field::new("raw_text", DataType::Utf8, true),
        Field::new(
            "vector",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dimensions as i32,
            ),
            true,
        ),
        Field::new("metadata", DataType::Utf8, true),
    ];
    for name in filterable_fields {
        fields.push(Field::new(name.clone(), DataType::Utf8, true));
    }
    Arc::new(Schema::new(fields))
}

fn rows_to_batch(rows: &[ChunkRow], schema: &Arc<Schema>) -> Result<RecordBatch, LanceError> {
    let dimensions = match &schema.field_with_name("vector")?.data_type() {
        DataType::FixedSizeList(_, dim) => *dim as usize,
        other => {
            return Err(LanceError::InvalidInput {
                message: format!("vector 列类型异常: {other:?}"),
            })
        }
    };
    if rows.is_empty() {
        return RecordBatch::try_new(schema.clone(), vec![]).map_err(|e| {
            LanceError::InvalidInput {
                message: e.to_string(),
            }
        });
    }
    for row in rows {
        if row.vector.len() != dimensions {
            return Err(LanceError::InvalidInput {
                message: format!(
                    "chunk {} 向量维度 {} 与表维度 {} 不一致",
                    row.chunk_id,
                    row.vector.len(),
                    dimensions
                ),
            });
        }
    }
    let string_col = |values: Vec<String>| Arc::new(StringArray::from(values)) as _;
    let mut columns: Vec<arrow_array::ArrayRef> = vec![
        string_col(rows.iter().map(|r| r.chunk_id.clone()).collect()),
        string_col(rows.iter().map(|r| r.document_id.clone()).collect()),
        Arc::new(Int32Array::from(
            rows.iter().map(|r| r.chunk_index).collect::<Vec<_>>(),
        )),
        string_col(rows.iter().map(|r| r.text.clone()).collect()),
        string_col(rows.iter().map(|r| r.raw_text.clone()).collect()),
    ];
    // 每行独立成向量：长度必须为 rows.len()，每项含 dimensions 个值（原实现误把整表扁平向量重复给每行）
    let vector_rows: Vec<Option<Vec<Option<f32>>>> = rows
        .iter()
        .map(|r| Some(r.vector.iter().map(|v| Some(*v)).collect::<Vec<_>>()))
        .collect();
    columns.push(Arc::new(FixedSizeListArray::from_iter_primitive::<
        Float32Type,
        _,
        _,
    >(vector_rows, dimensions as i32)));
    columns.push(string_col(
        rows.iter().map(|r| r.metadata.clone()).collect(),
    ));
    let filterable_count = schema.fields().len() - 7;
    for i in 0..filterable_count {
        // 与 Python _build_chunk_row 一致：缺失的过滤字段写 None（NULL），不写空串
        let values: Vec<Option<String>> = rows
            .iter()
            .map(|r| r.filterable_values.get(i).cloned().flatten())
            .collect();
        columns.push(Arc::new(StringArray::from(values)));
    }
    RecordBatch::try_new(schema.clone(), columns).map_err(|e| LanceError::InvalidInput {
        message: e.to_string(),
    })
}

/// RRF 融合：与主仓 `ranking.py:rrf_merge` 一致（alpha 默认 0.7，k 默认 60）。
pub fn rrf_merge(
    vector_hits: Vec<SearchHit>,
    bm25_hits: Vec<SearchHit>,
    k: i64,
    alpha: f64,
) -> Vec<SearchHit> {
    // 保序融合：与 Python dict 插入顺序一致（同分排序稳定）
    let mut order: Vec<String> = Vec::new();
    let mut merged: HashMap<String, SearchHit> = HashMap::new();
    for (idx, mut hit) in vector_hits.into_iter().enumerate() {
        let rank = (idx + 1) as i64;
        hit.rrf_score = Some(alpha / (k + rank) as f64);
        if !merged.contains_key(&hit.chunk_id) {
            order.push(hit.chunk_id.clone());
        }
        merged.insert(hit.chunk_id.clone(), hit);
    }
    for (idx, mut hit) in bm25_hits.into_iter().enumerate() {
        let rank = (idx + 1) as i64;
        let add = (1.0 - alpha) / (k + rank) as f64;
        match merged.get_mut(&hit.chunk_id) {
            Some(existing) => {
                existing.rrf_score = Some(existing.rrf_score.unwrap_or(0.0) + add);
                existing.bm25_score = hit.bm25_score;
                if existing.matched_by == "vector" {
                    existing.matched_by = "hybrid".to_string();
                }
            }
            None => {
                hit.rrf_score = Some(add);
                order.push(hit.chunk_id.clone());
                merged.insert(hit.chunk_id.clone(), hit);
            }
        }
    }
    let mut ordered: Vec<SearchHit> = order
        .into_iter()
        .filter_map(|id| merged.remove(&id))
        .collect();
    ordered.sort_by(|a, b| {
        b.rrf_score
            .unwrap_or(0.0)
            .partial_cmp(&a.rrf_score.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ordered
}

/// RRF 归一化置信度：与主仓 `normalize_rrf_confidence` 一致。
pub fn normalize_rrf_confidence(rrf_score: f64, k: i64) -> f64 {
    if k <= 0 {
        return 0.0;
    }
    let upper = 1.0 / (k + 1) as f64;
    if upper <= 0.0 {
        return 0.0;
    }
    (rrf_score / upper).clamp(0.0, 1.0)
}

/// 与主仓 `vector_score_from_distance` 一致。
pub fn vector_score_from_distance(distance: Option<f64>) -> Option<f64> {
    distance.map(|d| 1.0 / (1.0 + d))
}

fn display_text(raw_text: Option<String>, text: &str) -> String {
    match raw_text {
        Some(raw) if !raw.is_empty() => raw,
        _ => text.to_string(),
    }
}

fn batch_to_hits(batch: &RecordBatch, is_bm25: bool) -> Vec<SearchHit> {
    let col = |name: &str| batch.column_by_name(name);
    let text_of = |name: &str, row: usize| -> String {
        col(name)
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
            .map(|a| {
                if a.is_null(row) {
                    String::new()
                } else {
                    a.value(row).to_string()
                }
            })
            .unwrap_or_default()
    };
    let f64_of = |name: &str, row: usize| -> Option<f64> {
        col(name).and_then(|c| {
            if let Some(a) = c.as_any().downcast_ref::<Float32Array>() {
                if a.is_null(row) {
                    None
                } else {
                    Some(a.value(row) as f64)
                }
            } else if let Some(a) = c.as_any().downcast_ref::<Float64Array>() {
                if a.is_null(row) {
                    None
                } else {
                    Some(a.value(row))
                }
            } else {
                None
            }
        })
    };
    let mut hits = Vec::new();
    for row in 0..batch.num_rows() {
        let text = text_of("text", row);
        let hit = SearchHit {
            document_id: text_of("document_id", row),
            chunk_id: text_of("chunk_id", row),
            chunk_index: {
                let cell = col("chunk_index");
                // Python 侧 chunk_index 为 Int32，但 Lance 往返后可能为 Int64；两种都读，缺失才记 0
                let from_i32 = cell
                    .and_then(|c| c.as_any().downcast_ref::<Int32Array>())
                    .map(|a| a.value(row) as i64);
                let from_i64 = cell
                    .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
                    .map(|a| a.value(row));
                from_i32.or(from_i64).unwrap_or(0) as i32
            },
            text: display_text(col("raw_text").map(|_| text_of("raw_text", row)), &text),
            metadata: text_of("metadata", row),
            score: 0.0,
            vector_score: None,
            bm25_score: None,
            rrf_score: None,
            matched_by: if is_bm25 { "bm25" } else { "vector" }.to_string(),
        };
        let mut hit = hit;
        if is_bm25 {
            hit.bm25_score = f64_of("_score", row);
            hit.score = hit.bm25_score.unwrap_or(0.0);
        } else {
            hit.vector_score = vector_score_from_distance(f64_of("_distance", row));
            hit.score = hit.vector_score.unwrap_or(0.0);
        }
        hits.push(hit);
    }
    hits
}

/// 打开（或创建）检索表，并确保索引参数与主仓一致。
/// `create_if_missing` 为 true 时空表也会建索引定义前的表；索引需在有行后创建（与主仓一致）。
pub async fn ensure_table_and_indexes(
    db_uri: &str,
    table_name: &str,
    dimensions: usize,
    filterable_fields: &[String],
    distance_metric: &str,
    force_rebuild: bool,
) -> Result<(), LanceError> {
    let db = lancedb::connect(db_uri).execute().await?;
    let names = db.table_names().execute().await?;
    if !names.contains(&table_name.to_string()) {
        let schema = chunk_table_schema(dimensions, filterable_fields);
        let empty_scannable = lancedb::arrow::arrow_array::RecordBatchIterator::new(
            std::iter::once(Ok(RecordBatch::new_empty(schema.clone()))),
            schema.clone(),
        );
        db.create_table(
            table_name,
            Box::new(empty_scannable) as Box<dyn arrow_array::RecordBatchReader + Send>,
        )
        .execute()
        .await?;
    }
    let table = db.open_table(table_name).execute().await?;
    if table.count_rows(None).await? == 0 {
        return Ok(());
    }
    let existing: Vec<String> = table
        .list_indices()
        .await?
        .into_iter()
        .map(|idx| idx.name)
        .collect();
    let has = |name: &str| existing.iter().any(|n| n == name);
    if force_rebuild || !has("vector_idx") {
        let builder = IvfHnswSqIndexBuilder::default()
            .distance_type(parse_distance(distance_metric)?)
            .num_edges(24)
            .ef_construction(256)
            .max_iterations(50)
            .sample_rate(256);
        table
            .create_index(&["vector"], lancedb::index::Index::IvfHnswSq(builder))
            .name("vector_idx".to_string())
            .replace(force_rebuild)
            .execute()
            .await?;
    }
    if force_rebuild || !has("text_idx") {
        let builder = FtsIndexBuilder::default()
            .base_tokenizer(DEFAULT_FTS_BASE_TOKENIZER.to_string())
            .language(DEFAULT_FTS_LANGUAGE)?
            .max_token_length(Some(DEFAULT_FTS_MAX_TOKEN_LENGTH as usize))
            .lower_case(true)
            .stem(false)
            .remove_stop_words(false)
            .ascii_folding(false)
            .ngram_min_length(DEFAULT_FTS_NGRAM_MIN)
            .ngram_max_length(DEFAULT_FTS_NGRAM_MAX)
            .ngram_prefix_only(false);
        table
            .create_index(&["text"], lancedb::index::Index::FTS(builder))
            .name("text_idx".to_string())
            .replace(force_rebuild)
            .execute()
            .await?;
    }
    for field in filterable_fields {
        let idx_name = format!("{field}_idx");
        if force_rebuild || !has(&idx_name) {
            table
                .create_index(
                    &[field.as_str()],
                    lancedb::index::Index::BTree(BTreeIndexBuilder::default()),
                )
                .name(idx_name)
                .replace(force_rebuild)
                .execute()
                .await?;
        }
    }
    Ok(())
}

/// 写入已向量化的行（向量由调用方/Python 提供，本函数不做 embedding）。
pub async fn add_rows(db_uri: &str, table_name: &str, rows: &[ChunkRow]) -> Result<(), LanceError> {
    if rows.is_empty() {
        return Ok(());
    }
    let db = lancedb::connect(db_uri).execute().await?;
    let table = db.open_table(table_name).execute().await?;
    let schema = table.schema().await?;
    let batch = rows_to_batch(rows, &schema)?;
    table.add(batch).execute().await?;
    Ok(())
}

async fn collect_batches(query: lancedb::query::VectorQuery) -> Result<Vec<SearchHit>, LanceError> {
    let mut stream = query.execute().await?;
    let mut hits = Vec::new();
    while let Some(batch) = stream.try_next().await? {
        // vector 路径标记在外层改写；此处先按 bm25=false 收集向量分数
        hits.extend(batch_to_hits(&batch, false));
    }
    Ok(hits)
}

/// 执行检索：vector / bm25 / hybrid（RRF）。重排仍由 Python 侧在返回后处理（与主仓一致）。
pub async fn search(
    db_uri: &str,
    table_name: &str,
    request: &SearchRequest,
) -> Result<Vec<SearchHit>, LanceError> {
    if request.limit == 0 || request.vector_top_k == 0 || request.bm25_top_k == 0 {
        return Err(LanceError::InvalidInput {
            message: "top_k/limit 必须大于 0".to_string(),
        });
    }
    let db = lancedb::connect(db_uri).execute().await?;
    let table = db.open_table(table_name).execute().await?;
    let distance = parse_distance(&request.distance_metric)?;

    match request.mode {
        SearchMode::Vector => {
            let mut q = table
                .query()
                .nearest_to(request.query_vector.clone())?
                .distance_type(distance)
                .limit(request.limit);
            if let Some(ef) = request.ef_search {
                q = q.ef(ef);
            }
            if let Some(where_clause) = &request.where_clause {
                q = q.only_if(where_clause.as_str());
            }
            let hits = collect_batches(q).await?;
            Ok(hits)
        }
        SearchMode::Bm25 => {
            let mut q = table
                .query()
                .full_text_search(FullTextSearchQuery::new(request.query_text.clone()))
                .limit(request.limit);
            if let Some(where_clause) = &request.where_clause {
                q = q.only_if(where_clause.as_str());
            }
            let mut stream = q.execute().await?;
            let mut hits = Vec::new();
            while let Some(batch) = stream.try_next().await? {
                hits.extend(batch_to_hits(&batch, true));
            }
            Ok(hits)
        }
        SearchMode::Hybrid => {
            let mut vq = table
                .query()
                .nearest_to(request.query_vector.clone())?
                .distance_type(distance)
                .limit(request.vector_top_k);
            if let Some(ef) = request.ef_search {
                vq = vq.ef(ef);
            }
            if let Some(where_clause) = &request.where_clause {
                vq = vq.only_if(where_clause.as_str());
            }
            let vector_hits = collect_batches(vq).await?;

            let mut bq = table
                .query()
                .full_text_search(FullTextSearchQuery::new(request.query_text.clone()))
                .limit(request.bm25_top_k);
            if let Some(where_clause) = &request.where_clause {
                bq = bq.only_if(where_clause.as_str());
            }
            let mut stream = bq.execute().await?;
            let mut bm25_hits = Vec::new();
            while let Some(batch) = stream.try_next().await? {
                bm25_hits.extend(batch_to_hits(&batch, true));
            }

            let mut fused = rrf_merge(vector_hits, bm25_hits, request.rrf_k, request.rrf_alpha);
            for hit in &mut fused {
                hit.score = normalize_rrf_confidence(hit.rrf_score.unwrap_or(0.0), request.rrf_k);
            }
            fused.truncate(request.limit);
            Ok(fused)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_and_confidence_match_python() {
        // 与 ranking.py 行为一致性冒烟：同名候选融合、单边候选保留、归一化钳制
        let v = vec![SearchHit {
            document_id: "d".into(),
            chunk_id: "a".into(),
            chunk_index: 0,
            text: "甲".into(),
            metadata: "{}".into(),
            score: 0.0,
            vector_score: Some(0.9),
            bm25_score: None,
            rrf_score: None,
            matched_by: "vector".into(),
        }];
        let b = vec![SearchHit {
            document_id: "d".into(),
            chunk_id: "a".into(),
            chunk_index: 0,
            text: "甲".into(),
            metadata: "{}".into(),
            score: 0.0,
            vector_score: None,
            bm25_score: Some(2.5),
            rrf_score: None,
            matched_by: "bm25".into(),
        }];
        let fused = rrf_merge(v, b, 60, 0.7);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].matched_by, "hybrid");
        let expected = 0.7 / 61.0 + 0.3 / 61.0;
        assert!((fused[0].rrf_score.unwrap() - expected).abs() < 1e-12);
        // 浮点边界：0.7/61+0.3/61 与 1/61 的比值在 f64 下为 0.9999999999999998（与 Python 同值），用容差断言
        assert!((normalize_rrf_confidence(expected, 60) - 1.0).abs() < 1e-12);
        assert_eq!(normalize_rrf_confidence(0.0, 60), 0.0);
        assert_eq!(vector_score_from_distance(Some(0.0)), Some(1.0));
    }
}
