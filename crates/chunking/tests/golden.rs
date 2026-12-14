//! 黄金等价测试：Rust 分块结果必须与 Python 导出结果逐块一致。
//!
//! P1-3 完成分块实现后，移除 `#[ignore]` 并纳入 CI 门禁。

use std::fs;
use std::path::PathBuf;

use openfic_chunking::fixtures::{fixtures_dir, load_expected, sha256_hex};
use openfic_chunking::{split_text, ChunkerConfig};

#[test]
#[ignore = "P1-3：分块实现完成后启用"]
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
