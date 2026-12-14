# -*- coding: utf-8 -*-
"""从 Python 实现导出黄金期望（fixtures/expected/*.json）。

- 以**文件路径独立加载** chunking.py，避免触发 app 包的循环导入与重依赖。
- 仓库内只写入：参数 + 输入 SHA-256 + 分块 SHA-256 + 分隔符，不含原文以外的敏感信息
  （合成用例本身可公开；真实稿件请走 --private-dir，仅输出哈希清单）。
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path

DEFAULT_CHUNKING = r"D:\小说阅读器\创作平台\backend\app\retrieval\internal\indexing\chunking.py"


def load_chunking(path: Path):
    spec = importlib.util.spec_from_file_location("openfic_chunking_py", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"无法加载分块模块: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def detect_separator(module, text: str) -> str:
    detector = getattr(module, "_detect_paragraph_sep", None)
    if callable(detector):
        return detector(text)
    return "\n\n" if "\n\n" in text else "\n"


def export_case(module, input_path: Path, chunk_size: int, chunk_overlap: int) -> dict:
    raw = input_path.read_bytes()
    text = raw.decode("utf-8")
    chunker = module.RecursiveCharacterChunker(
        chunk_size=chunk_size, chunk_overlap=chunk_overlap
    )
    chunks = chunker.split_text(text)
    return {
        "name": input_path.stem,
        "chunk_size": chunk_size,
        "chunk_overlap": chunk_overlap,
        "input_sha256": sha256_hex(raw),
        "chunk_sha256": [sha256_hex(chunk.encode("utf-8")) for chunk in chunks],
        "separator": detect_separator(module, text),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="导出黄金期望")
    parser.add_argument(
        "--chunking",
        default=os.environ.get("OPENFIC_CHUNKING_PY", DEFAULT_CHUNKING),
        help="Python 分块实现路径（chunking.py）",
    )
    parser.add_argument(
        "--fixtures",
        default=str(Path(__file__).resolve().parent.parent / "fixtures"),
        help="fixtures 目录",
    )
    parser.add_argument(
        "--private-dir",
        default=None,
        help="可选：本地私有语料目录，仅输出哈希清单（不含原文）",
    )
    args = parser.parse_args()

    module = load_chunking(Path(args.chunking))
    fixtures = Path(args.fixtures)
    synthetic_dir = fixtures / "synthetic"
    expected_dir = fixtures / "expected"
    expected_dir.mkdir(parents=True, exist_ok=True)

    cases = json.loads((fixtures / "cases.json").read_text(encoding="utf-8"))["cases"]
    for case in cases:
        input_path = synthetic_dir / f"{case['name']}.txt"
        if not input_path.exists():
            raise SystemExit(f"缺少输入文件: {input_path}")
        payload = export_case(
            module, input_path, case["chunk_size"], case["chunk_overlap"]
        )
        target = expected_dir / f"{case['name']}.json"
        target.write_text(
            json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        print(f"  + {target.name} chunks={len(payload['chunk_sha256'])} sep={payload['separator']!r}")

    if args.private_dir:
        private_dir = Path(args.private_dir)
        manifest_dir = fixtures / "private-manifest"
        manifest_dir.mkdir(parents=True, exist_ok=True)
        for input_path in sorted(private_dir.glob("*.txt")):
            payload = export_case(module, input_path, 800, 100)
            target = manifest_dir / f"{input_path.stem}.json"
            target.write_text(
                json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
            )
            print(f"  + (private) {target.name}")

    print(f"完成：{len(cases)} 个合成用例 -> {expected_dir}")


if __name__ == "__main__":
    main()
