# -*- coding: utf-8 -*-
"""P1-6 性能基准：主仓 Python 分块 vs Rust sidecar（经桥接 on 模式，含 IPC 开销）。

用法:
    python tools/bench.py [--sizes 5000,50000] [--chunk-size 800] [--chunk-overlap 100]
                         [--py-iters 15] [--rs-iters 30] [--sidecar PATH] [--python-chunking PATH]

门禁: 每个文本规模 Rust P95 <= Python P95（不劣于基线）；输出 P50/P95 与首调启动耗时（不计入门禁）。
"""

from __future__ import annotations

import argparse
import math
import os
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "bridge"))

from openfic_rust_bridge import DEFAULT_CHUNKING_PY, RustChunkingBridge, load_python_chunking  # noqa: E402

PARAGRAPHS = [
    "她推开门，屋里没有开灯，窗帘缝里透进一线光。",
    "他站在门口，手里的钥匙已经攥得发潮，却迟迟没有动。",
    "远处传来钟声，一下又一下，像是在数着这个漫长的夜晚。",
    "“你终于回来了。”她轻声说，声音里听不出是埋怨还是松了一口气。",
    "门外脚步声渐远，走廊尽头只剩下声控灯熄灭前的最后一点微光。",
]


def build_text(target_chars: int) -> str:
    parts = []
    total = 0
    index = 0
    while total < target_chars:
        paragraph = PARAGRAPHS[index % len(PARAGRAPHS)]
        parts.append(paragraph)
        total += len(paragraph) + 2
        index += 1
    return "\n\n".join(parts)


def percentile(sorted_values: list[float], pct: float) -> float:
    if not sorted_values:
        return 0.0
    rank = max(0, math.ceil(pct / 100.0 * len(sorted_values)) - 1)
    return sorted_values[min(rank, len(sorted_values) - 1)]


def measure(callable_, iterations: int) -> list[float]:
    samples = []
    for _ in range(iterations):
        started = time.perf_counter()
        callable_()
        samples.append((time.perf_counter() - started) * 1000.0)
    return samples


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sizes", default="5000,50000")
    parser.add_argument("--chunk-size", type=int, default=800)
    parser.add_argument("--chunk-overlap", type=int, default=100)
    parser.add_argument("--backend", choices=["sidecar", "pyo3"], default="sidecar")
    parser.add_argument("--py-iters", type=int, default=15)
    parser.add_argument("--rs-iters", type=int, default=30)
    parser.add_argument("--sidecar", default=None)
    parser.add_argument("--python-chunking", default=os.environ.get("OPENFIC_CHUNKING_PY", DEFAULT_CHUNKING_PY))
    args = parser.parse_args()

    def sidecar_path() -> Path:
        if args.sidecar:
            return Path(args.sidecar)
        exe = "openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar"
        for profile in ("release", "debug"):
            candidate = REPO_ROOT / "target" / profile / exe
            if candidate.exists():
                return candidate
        raise SystemExit("未找到 openfic-sidecar，请先 cargo build --release -p openfic-sidecar")

    module = load_python_chunking(Path(args.python_chunking))
    sizes = [int(value) for value in args.sizes.split(",") if value.strip()]
    failures = []

    print(f"backend={args.backend} chunk_size={args.chunk_size} chunk_overlap={args.chunk_overlap} sidecar={sidecar_path() if args.backend == 'sidecar' else '-'}")
    with RustChunkingBridge(
        python_chunking=module, mode="on", sidecar_path=sidecar_path(), timeout=10.0, backend=args.backend
    ) as bridge:
        for size in sizes:
            text = build_text(size)
            actual_chars = len(text)

            def py_call():
                return module.RecursiveCharacterChunker(
                    chunk_size=args.chunk_size, chunk_overlap=args.chunk_overlap
                ).split_text(text)

            expected = py_call()
            # 预热 Python
            py_call()
            started = time.perf_counter()
            first = bridge.split_text(text, args.chunk_size, args.chunk_overlap)
            startup_ms = (time.perf_counter() - started) * 1000.0
            if first != expected:
                failures.append(f"size={size} rust 结果与 Python 不一致")
                print(f"[FAIL] size={size} rust 结果与 Python 不一致")

            py_samples = measure(py_call, args.py_iters)
            rs_samples = measure(
                lambda: bridge.split_text(text, args.chunk_size, args.chunk_overlap), args.rs_iters
            )
            for _ in range(2):
                if bridge.split_text(text, args.chunk_size, args.chunk_overlap) != expected:
                    failures.append(f"size={size} rust 二次校验不一致")
            py_samples.sort()
            rs_samples.sort()
            py50, py95 = percentile(py_samples, 50), percentile(py_samples, 95)
            rs50, rs95 = percentile(rs_samples, 50), percentile(rs_samples, 95)
            ok = rs95 <= py95
            if not ok:
                failures.append(f"size={size} Rust P95 {rs95:.3f}ms > Python P95 {py95:.3f}ms")
            print(
                f"[{'PASS' if ok else 'FAIL'}] chars={actual_chars} chunks={len(expected)} | "
                f"python p50={py50:.3f}ms p95={py95:.3f}ms | "
                f"rust({args.backend}) p50={rs50:.3f}ms p95={rs95:.3f}ms | "
                f"p95_speedup={py95 / rs95 if rs95 > 0 else float('inf'):.2f}x | first_call={startup_ms:.2f}ms"
            )
        stats = bridge.stats
    print(f"bridge stats: {stats}")
    if stats.get("fallbacks"):
        failures.append(f"bench 期间出现 {stats['fallbacks']} 次降级")
    print("BENCH: " + ("OK" if not failures else "FAIL: " + "; ".join(failures)))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
