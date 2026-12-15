# -*- coding: utf-8 -*-
"""P1-5 桥接端到端黑盒巡检：环境变量开关 + 真实 sidecar + 主仓 Python。

用法: python tools/bridge_shadow_check.py [--sidecar PATH] [--python-chunking PATH] [--cases N] [--seed S]

覆盖:
- off（sidecar 指向不存在路径）：结果与 Python 一致且完全不接触 sidecar；
- shadow（真实 sidecar）：12 黄金 + N 随机语料影子差异为 0、异常为 0；
- on（真实 sidecar）：结果与 Python 一致、rust_ok=N、无降级；
- on / shadow（sidecar 不存在）：自动降级回 Python，不抛异常。
"""

from __future__ import annotations

import argparse
import json
import os
import random
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "bridge"))

from openfic_rust_bridge import DEFAULT_CHUNKING_PY, RustChunkingBridge, load_python_chunking  # noqa: E402


def fixture_cases():
    fixtures = REPO_ROOT / "fixtures"
    cases = []
    for case in json.loads((fixtures / "cases.json").read_text(encoding="utf-8"))["cases"]:
        raw = (fixtures / "synthetic" / f"{case['name']}.txt").read_bytes()
        cases.append((case["name"], raw.decode("utf-8"), case["chunk_size"], case["chunk_overlap"]))
    return cases


def random_cases(count: int, seed: int):
    rng = random.Random(seed)
    pieces = [
        "第一段内容", "她推开门，屋里没有开灯。", "他站在门口！", "远处传来钟声？",
        "abc", "hello world", "…", "尾巴", "😀", "中文测试",
        "\n", "\n\n", "\r\n", " ", "\t", "。", "！", "？", "!", "?", "\u3000",
    ]
    cases = []
    for index in range(count):
        text = "".join(rng.choice(pieces) for _ in range(rng.randint(0, 40)))
        chunk_size = rng.choice([1, 2, 3, 5, 8, 13, 20, 40, 80])
        chunk_overlap = rng.choice([0, 1, 2, 3, 5, 10, 99])
        cases.append((f"random_{index}", text, chunk_size, chunk_overlap))
    return cases


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sidecar", default=str(REPO_ROOT / "target" / "debug" / ("openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar")))
    parser.add_argument("--python-chunking", default=os.environ.get("OPENFIC_CHUNKING_PY", DEFAULT_CHUNKING_PY))
    parser.add_argument("--cases", type=int, default=100)
    parser.add_argument("--seed", type=int, default=20261215)
    args = parser.parse_args()

    module = load_python_chunking(args.python_chunking)
    cases = fixture_cases() + random_cases(args.cases, args.seed)
    sidecar = str(Path(args.sidecar))
    missing = str(REPO_ROOT / "target" / "definitely-missing" / "openfic-sidecar.exe")
    if not Path(sidecar).exists():
        raise SystemExit(f"缺少 sidecar: {sidecar}")

    def python_chunks(text, chunk_size, chunk_overlap):
        return module.RecursiveCharacterChunker(chunk_size=chunk_size, chunk_overlap=chunk_overlap).split_text(text)

    failures = []

    def run_scenario(label, mode, sidecar_path, check):
        env = {"OPENFIC_RUST_CHUNKING": mode, "OPENFIC_RUST_SIDECAR": sidecar_path}
        old = {k: os.environ.get(k) for k in env}
        os.environ.update(env)
        try:
            with RustChunkingBridge(python_chunking=module) as bridge:
                expected = [(name, python_chunks(text, cs, co)) for name, text, cs, co in cases]
                actual = [bridge.split_text(text, cs, co) for _, text, cs, co in cases]
                stats = bridge.stats
            mismatched = [name for (name, exp), act in zip(expected, actual) if exp != act]
            ok, detail = check(stats, mismatched)
            print(f"[{'PASS' if ok else 'FAIL'}] {label} :: {detail}")
            if not ok:
                failures.append(label)
        except Exception as exc:  # noqa: BLE001
            print(f"[FAIL] {label} :: 未捕获异常 {exc!r}")
            failures.append(label)
        finally:
            for key, value in old.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value

    n = len(cases)

    run_scenario(
        "off + sidecar 不存在：结果与 Python 一致且不接触 sidecar", "off", missing,
        lambda s, m: (
            not m and s["python_calls"] == n and s["rust_ok"] == 0 and s["rust_errors"] == 0 and s["fallbacks"] == 0,
            f"cases={n} stats={s} mismatch={m[:3]}",
        ),
    )
    run_scenario(
        "shadow + 真实 sidecar：影子对比全部一致(差异=0)", "shadow", sidecar,
        lambda s, m: (
            not m and s["shadow_checked"] == n and s["shadow_diffs"] == 0 and s["rust_errors"] == 0 and s["python_calls"] == n,
            f"cases={n} stats={s} mismatch={m[:3]}",
        ),
    )
    run_scenario(
        "on + 真实 sidecar：Rust 结果与 Python 逐条一致", "on", sidecar,
        lambda s, m: (
            not m and s["rust_ok"] == n and s["fallbacks"] == 0 and s["rust_errors"] == 0 and s["python_calls"] == 0,
            f"cases={n} stats={s} mismatch={m[:3]}",
        ),
    )
    run_scenario(
        "on + sidecar 不存在：自动降级回 Python", "on", missing,
        lambda s, m: (
            not m and s["fallbacks"] == n and s["rust_errors"] == n and s["python_calls"] == n,
            f"cases={n} stats={s} mismatch={m[:3]}",
        ),
    )
    run_scenario(
        "shadow + sidecar 不存在：静默降级回 Python(差异=0,无异常)", "shadow", missing,
        lambda s, m: (
            not m and s["rust_errors"] == n and s["shadow_checked"] == 0 and s["shadow_diffs"] == 0 and s["python_calls"] == n,
            f"cases={n} stats={s} mismatch={m[:3]}",
        ),
    )

    print(f"SUMMARY: {5 - len(failures)}/5 scenarios passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
