# -*- coding: utf-8 -*-
"""Rust 与主仓 Python 分块实现的差分比对工具。

用法:
    python tools/compare.py [--cli PATH] [--cases N] [--seed S] [--python-chunking PATH]

- 除 fixtures 的黄金用例外，生成确定性随机语料，逐条比较 chunks 与 separator。
- separator 采用原始输入口径（与 SplitOutcome.separator / export_fixtures.py 一致）。
- 缺省调用已构建的 target/debug/examples/split_cli.exe；缺失时自动 cargo build。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import pathlib
import random
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CHUNKING = os.environ.get(
    "OPENFIC_CHUNKING_PY",
    r"D:\小说阅读器\创作平台\backend\app\retrieval\internal\indexing\chunking.py",
)


def load_chunking(path: Path):
    spec = importlib.util.spec_from_file_location("openfic_chunking_py_compare", path)
    if spec is None or spec.loader is None:
        raise SystemExit(f"无法加载分块模块: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def resolve_cli(cli_arg: str | None) -> Path:
    if cli_arg:
        cli = Path(cli_arg)
        if not cli.exists():
            raise SystemExit(f"找不到 Rust CLI: {cli}")
        return cli
    exe = "split_cli.exe" if os.name == "nt" else "split_cli"
    cli = REPO_ROOT / "target" / "debug" / "examples" / exe
    if not cli.exists():
        subprocess.run(
            ["cargo", "build", "--quiet", "-p", "openfic-chunking", "--example", "split_cli"],
            cwd=REPO_ROOT,
            check=True,
        )
    if not cli.exists():
        raise SystemExit(f"Rust CLI 未生成: {cli}")
    return cli


def fixture_cases() -> list[tuple[str, str, int, int]]:
    fixtures = REPO_ROOT / "fixtures"
    cases = []
    for case in json.loads((fixtures / "cases.json").read_text(encoding="utf-8"))["cases"]:
        raw = (fixtures / "synthetic" / f"{case['name']}.txt").read_bytes()
        cases.append((case["name"], raw.decode("utf-8"), case["chunk_size"], case["chunk_overlap"]))
    return cases


def random_cases(count: int, seed: int) -> list[tuple[str, str, int, int]]:
    rng = random.Random(seed)
    pieces = [
        "第一段内容", "她推开门，屋里没有开灯。", "他站在门口！", "远处传来钟声？",
        "abc", "hello world", "…", "尾巴", "😀", "中文测试",
        "\n", "\n\n", "\r\n", " ", "\t", "。", "！", "？", "!", "?", "\u3000",
    ]
    cases = []
    for index in range(count):
        length = rng.randint(0, 50)
        text = "".join(rng.choice(pieces) for _ in range(length))
        if rng.random() < 0.15:
            text = "  \n" + text + " \t\n"
        chunk_size = rng.choice([0, 1, 2, 3, 5, 8, 13, 20, 40, 80])
        chunk_overlap = rng.choice([0, 1, 2, 3, 5, 10, 99, chunk_size])
        cases.append((f"random_{index}", text, chunk_size, chunk_overlap))
    return cases


def main() -> None:
    parser = argparse.ArgumentParser(description="Rust 与 Python 分块差分比对")
    parser.add_argument("--cli", default=None, help="Rust split_cli 路径")
    parser.add_argument("--cases", type=int, default=400, help="随机用例数量")
    parser.add_argument("--seed", type=int, default=20261215)
    parser.add_argument("--python-chunking", default=DEFAULT_CHUNKING)
    args = parser.parse_args()

    module = load_chunking(Path(args.python_chunking))
    cli = resolve_cli(args.cli)
    cases = fixture_cases() + random_cases(args.cases, args.seed)

    proc = subprocess.Popen(
        [str(cli)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    assert proc.stdin is not None and proc.stdout is not None
    mismatches = []
    for name, text, chunk_size, chunk_overlap in cases:
        payload = {"text": text, "chunk_size": chunk_size, "chunk_overlap": chunk_overlap}
        proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            mismatches.append((name, "Rust CLI 无响应", None))
            break
        rust = json.loads(line)
        if "error" in rust:
            mismatches.append((name, f"Rust CLI 解析错误: {rust['error']}", None))
            continue
        chunker = module.RecursiveCharacterChunker(chunk_size=chunk_size, chunk_overlap=chunk_overlap)
        expected_chunks = chunker.split_text(text)
        expected_sep = "\n\n" if "\n\n" in text else "\n"
        if rust["chunks"] != expected_chunks or rust["separator"] != expected_sep:
            mismatches.append(
                (name, {"expected": [expected_chunks, expected_sep], "actual": [rust["chunks"], rust["separator"]]}, payload)
            )
    try:
        proc.stdin.close()
    except OSError:
        pass
    proc.wait(timeout=30)
    stderr = proc.stderr.read() if proc.stderr else ""
    if mismatches:
        for name, detail, payload in mismatches[:10]:
            print(f"MISMATCH {name}: {detail}")
            if payload is not None:
                print(f"  params: chunk_size={payload['chunk_size']} chunk_overlap={payload['chunk_overlap']} text={payload['text'][:80]!r}")
        print(f"FAIL: {len(mismatches)}/{len(cases)} cases mismatched")
        sys.exit(1)
    print(f"OK: {len(cases)}/{len(cases)} cases matched (fixtures={len(fixture_cases())}, random={args.cases}, seed={args.seed})")
    if stderr.strip():
        print("Rust CLI stderr:", stderr.strip()[:500])


if __name__ == "__main__":
    main()
