# -*- coding: utf-8 -*-
"""P1-6 回滚与降级演练：开关切换、sidecar 运行时崩溃自愈、sidecar 缺失降级。

用法: python tools/rollback_drill.py [--sidecar PATH] [--python-chunking PATH]
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "bridge"))

from openfic_rust_bridge import DEFAULT_CHUNKING_PY, RustChunkingBridge, load_python_chunking  # noqa: E402


def load_cases():
    fixtures = REPO_ROOT / "fixtures"
    cases = []
    for case in json.loads((fixtures / "cases.json").read_text(encoding="utf-8"))["cases"]:
        raw = (fixtures / "synthetic" / f"{case['name']}.txt").read_bytes()
        cases.append((case["name"], raw.decode("utf-8"), case["chunk_size"], case["chunk_overlap"]))
    return cases


class Harness:
    def __init__(self, module, sidecar):
        self.module = module
        self.sidecar = str(sidecar)
        self.results = []

    def record(self, name, ok, detail=""):
        self.results.append((name, ok, detail))
        print(f"[{'PASS' if ok else 'FAIL'}] {name}{(' :: ' + detail) if detail else ''}")

    def py(self, text, cs, co):
        return self.module.RecursiveCharacterChunker(chunk_size=cs, chunk_overlap=co).split_text(text)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sidecar", default=str(REPO_ROOT / "target" / "release" / ("openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar")))
    parser.add_argument("--python-chunking", default=os.environ.get("OPENFIC_CHUNKING_PY", DEFAULT_CHUNKING_PY))
    args = parser.parse_args()
    module = load_python_chunking(args.python_chunking)
    h = Harness(module, args.sidecar)
    if not Path(args.sidecar).exists():
        raise SystemExit(f"缺少 sidecar: {args.sidecar}")
    cases = load_cases()
    missing = str(REPO_ROOT / "target" / "definitely-missing" / "openfic-sidecar.exe")

    # 1) 开关切回：on -> off（结果逐条一致，off 不触达 sidecar）
    try:
        on_out = []
        with RustChunkingBridge(python_chunking=module, mode="on", sidecar_path=args.sidecar) as b_on:
            for _, text, cs, co in cases:
                on_out.append(b_on.split_text(text, cs, co))
            on_stats = b_on.stats
        off_out = []
        with RustChunkingBridge(python_chunking=module, mode="off", sidecar_path=missing) as b_off:
            for _, text, cs, co in cases:
                off_out.append(b_off.split_text(text, cs, co))
            off_stats = b_off.stats
        expected = [h.py(text, cs, co) for _, text, cs, co in cases]
        ok = on_out == expected and off_out == expected and on_stats["fallbacks"] == 0 and off_stats["rust_ok"] == 0 and off_stats["rust_errors"] == 0 and off_stats["fallbacks"] == 0
        h.record("开关切回 on->off 输出逐条一致且 off 无 sidecar 调用", ok, f"on={on_stats['rust_ok']} off_python={off_stats['python_calls']} cases={len(cases)}")
    except Exception as exc:  # noqa: BLE001
        h.record("开关切回 on->off", False, repr(exc))

    # 2) 运行中 sidecar 崩溃（on）：下一次调用自动重连/降级，结果仍等于 Python
    try:
        with RustChunkingBridge(python_chunking=module, mode="on", sidecar_path=args.sidecar) as bridge:
            name, text, cs, co = cases[0]
            first = bridge.split_text(text, cs, co)
            proc = bridge._client._proc  # noqa: SLF001 - 演练需要模拟进程崩溃
            pid1 = proc.pid
            proc.kill()
            proc.wait(timeout=5)
            second = bridge.split_text(text, cs, co)
            pid2 = bridge._client._proc.pid if bridge._client._proc is not None else None
            stats = bridge.stats
        expected = h.py(text, cs, co)
        ok = first == expected and second == expected and stats["rust_errors"] == 0 and (pid2 != pid1)
        h.record("on 模式 sidecar 运行中崩溃后自动重连且结果一致", ok, f"pid {pid1}->{pid2} stats={stats}")
    except Exception as exc:  # noqa: BLE001
        h.record("on 模式 sidecar 运行中崩溃自愈", False, repr(exc))

    # 3) 运行中 sidecar 崩溃（shadow）：静默重连/降级，返回 Python 且不抛异常
    try:
        with RustChunkingBridge(python_chunking=module, mode="shadow", sidecar_path=args.sidecar) as bridge:
            name, text, cs, co = cases[1]
            first = bridge.split_text(text, cs, co)
            proc = bridge._client._proc  # noqa: SLF001
            pid1 = proc.pid
            proc.kill()
            proc.wait(timeout=5)
            second = bridge.split_text(text, cs, co)
            pid2 = bridge._client._proc.pid if bridge._client._proc is not None else None
            stats = bridge.stats
        expected = h.py(text, cs, co)
        ok = first == expected and second == expected and stats["shadow_diffs"] == 0 and stats["shadow_checked"] + stats["rust_errors"] == 2
        h.record("shadow 模式 sidecar 崩溃后静默恢复且结果一致", ok, f"pid {pid1}->{pid2} stats={stats}")
    except Exception as exc:  # noqa: BLE001
        h.record("shadow 模式 sidecar 崩溃恢复", False, repr(exc))

    # 4) sidecar 版本回退/缺失模拟：指向不存在的可执行文件，on 模式自动降级
    try:
        with RustChunkingBridge(python_chunking=module, mode="on", sidecar_path=missing) as bridge:
            for _, text, cs, co in cases:
                got = bridge.split_text(text, cs, co)
                if got != h.py(text, cs, co):
                    raise AssertionError("降级结果不一致")
            stats = bridge.stats
        ok = stats["fallbacks"] == len(cases) and stats["rust_errors"] == len(cases) and stats["python_calls"] == len(cases)
        h.record("sidecar 不可用（版本回退/缺失）时 on 模式全部自动降级且结果一致", ok, f"stats={stats}")
    except Exception as exc:  # noqa: BLE001
        h.record("sidecar 不可用降级", False, repr(exc))

    failed = [name for name, ok, _ in h.results if not ok]
    print(f"SUMMARY: {len(h.results) - len(failed)}/{len(h.results)} drills passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
