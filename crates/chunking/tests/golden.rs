//! 黄金等价测试：Rust 分块结果必须与 Python 导出结果逐块一致。
//!
//! separator 口径：期望文件由 tools/export_fixtures.py 按原始输入探测，
//! Rust 的 SplitOutcome.separator 同样按原始输入计算（见 chunking::split_text）；
//! 内部切分使用 strip 后文本探测的分隔符，两者仅在双换行恰好位于首尾被
//! strip 掉时不同（如 blank_lines_only：原始口径为双换行，strip 后为空）。

use std::fs;
use std::path::PathBuf;

use openfic_chunking::fixtures::{fixtures_dir, load_expected, sha256_hex};
use openfic_chunking::{split_text, ChunkerConfig};

#[test]
fn golden_chunks_match_python() {
    let expected_dir = fixtures_dir().join("expected");
    let synthetic_dir = fixtures_dir().join("synthetic");

    let mut paths: Vec<PathBuf> = fs::read_dir(&expected_dir)
        .expect("缺少 fixtures/expected 目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .map(|value| value.to_string_lossy() == "json")
                .unwrap_or(false)
        })
        .collect();
    paths.sort();

    for path in paths {
        let fixture = load_expected(&path);
        let input = fs::read_to_string(synthetic_dir.join(format!("{}.txt", fixture.name)))
            .unwrap_or_else(|err| panic!("读取输入失败 {}: {err}", fixture.name));

        let outcome = split_text(
            &input,
            ChunkerConfig {
                chunk_size: fixture.chunk_size,
                chunk_overlap: fixture.chunk_overlap,
            },
        );

        let actual: Vec<String> = outcome
            .chunks
            .iter()
            .map(|chunk| sha256_hex(chunk.as_bytes()))
            .collect();

        assert_eq!(actual, fixture.chunk_sha256, "分块不一致: {}", fixture.name);
        assert_eq!(
            outcome.separator, fixture.separator,
            "分隔符不一致: {}",
            fixture.name
        );
    }
}
