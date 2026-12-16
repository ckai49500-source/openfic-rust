//! 黄金语料完整性校验（P1-1 起即生效）。
//!
//! 保证：每个合成用例都有期望文件；期望文件里的输入哈希与实际输入一致；
//! 哈希格式合法；分隔符取值合法。

use std::fs;
use std::path::PathBuf;

use openfic_chunking::fixtures::{fixtures_dir, is_sha256_hex, load_expected, sha256_hex};

fn synthetic_dir() -> PathBuf {
    fixtures_dir().join("synthetic")
}

fn expected_dir() -> PathBuf {
    fixtures_dir().join("expected")
}

fn has_extension(path: &std::path::Path, ext: &str) -> bool {
    path.extension()
        .map(|value| value.to_string_lossy() == ext)
        .unwrap_or(false)
}

#[test]
fn every_synthetic_case_has_expected_fixture() {
    let mut names: Vec<String> = fs::read_dir(synthetic_dir())
        .expect("缺少 fixtures/synthetic 目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| has_extension(path, "txt"))
        .filter_map(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();

    assert!(!names.is_empty(), "fixtures/synthetic 为空");

    for name in names {
        let expected = expected_dir().join(format!("{name}.json"));
        assert!(expected.exists(), "缺少期望文件: {}", expected.display());
    }
}

#[test]
fn expected_fixtures_match_inputs() {
    let mut paths: Vec<PathBuf> = fs::read_dir(expected_dir())
        .expect("缺少 fixtures/expected 目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| has_extension(path, "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "fixtures/expected 为空");

    for path in paths {
        let fixture = load_expected(&path);
        let input = synthetic_dir().join(format!("{}.txt", fixture.name));
        let bytes = fs::read(&input)
            .unwrap_or_else(|err| panic!("读取输入失败 {}: {err}", input.display()));

        assert!(
            is_sha256_hex(&fixture.input_sha256),
            "input_sha256 格式错误: {}",
            fixture.name
        );
        assert_eq!(
            sha256_hex(&bytes),
            fixture.input_sha256,
            "输入哈希不一致: {}",
            fixture.name
        );
        for hash in &fixture.chunk_sha256 {
            assert!(
                is_sha256_hex(hash),
                "chunk_sha256 格式错误: {}",
                fixture.name
            );
        }
        assert!(
            fixture.separator == "\n" || fixture.separator == "\n\n",
            "separator 非法: {}",
            fixture.name
        );
    }
}
