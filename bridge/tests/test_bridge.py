# -*- coding: utf-8 -*-
"""P1-5 桥接测试：off / shadow / on、影子差异、异常降级与真实 sidecar 一致性。"""

from __future__ import annotations

import hashlib
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

BRIDGE_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = BRIDGE_DIR.parent
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

import openfic_rust_bridge as bridge_pkg  # noqa: E402
from openfic_rust_bridge import RustChunkingBridge, SidecarError, load_python_chunking  # noqa: E402


def _sidecar_path() -> Path:
    env = os.environ.get("OPENFIC_RUST_SIDECAR")
    if env:
        return Path(env)
    exe = "openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar"
    return REPO_ROOT / "target" / "debug" / exe


def _chunking_path() -> Path:
    env = os.environ.get("OPENFIC_CHUNKING_PY")
    if env:
        return Path(env)
    return Path(bridge_pkg.DEFAULT_CHUNKING_PY)


class FakeClient:
    def __init__(self, result=None, error=None):
        self.calls = []
        self.result = result
        self.error = error
        self.closed = False

    def chunk_split(self, text, chunk_size, chunk_overlap):
        self.calls.append((text, chunk_size, chunk_overlap))
        if self.error is not None:
            raise self.error
        return self.result

    def close(self):
        self.closed = True


class BridgeTestBase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        chunking_path = _chunking_path()
        if not chunking_path.exists():
            raise unittest.SkipTest(f"缺少主仓 Python 分块实现: {chunking_path}")
        cls.module = load_python_chunking(chunking_path)
        cls.sidecar = _sidecar_path()
        if not cls.sidecar.exists():
            raise unittest.SkipTest(f"缺少 sidecar 可执行文件（先 cargo build -p openfic-sidecar）: {cls.sidecar}")
        fixtures = REPO_ROOT / "fixtures"
        cls.cases = []
        for case in json.loads((fixtures / "cases.json").read_text(encoding="utf-8"))["cases"]:
            raw = (fixtures / "synthetic" / f"{case['name']}.txt").read_bytes()
            cls.cases.append((case["name"], raw.decode("utf-8"), case["chunk_size"], case["chunk_overlap"]))

    def python_chunks(self, text, chunk_size, chunk_overlap):
        return self.module.RecursiveCharacterChunker(
            chunk_size=chunk_size, chunk_overlap=chunk_overlap
        ).split_text(text)

    def test_off_calls_python_only_and_never_touches_client(self):
        fake = FakeClient(error=AssertionError("off 模式不应调用 sidecar"))
        bridge = RustChunkingBridge(python_chunking=self.module, mode="off", client=fake)
        self.assertEqual(bridge.split_text("段落A内容\n\n段落B内容", 6, 3), ["段落A内容", "A内容段落B内容"])
        self.assertEqual(fake.calls, [])
        self.assertEqual(bridge.stats["python_calls"], 1)
        self.assertEqual(bridge.stats["rust_ok"], 0)
        self.assertEqual(bridge.stats["fallbacks"], 0)
        # 缺省 sidecar 路径不存在也不影响 off 模式
        bridge2 = RustChunkingBridge(
            python_chunking=self.module, mode="off", sidecar_path=REPO_ROOT / "target" / "not-exists.exe"
        )
        self.assertEqual(bridge2.split_text("abc", 800, 100), ["abc"])
        bridge.close()
        bridge2.close()

    def test_env_flag_and_unknown_mode_falls_back_to_off(self):
        for value, expected in [("off", "off"), ("shadow", "shadow"), ("on", "on"), ("weird", "off")]:
            with mock.patch.dict(os.environ, {"OPENFIC_RUST_CHUNKING": value}):
                bridge = RustChunkingBridge(python_chunking=self.module, sidecar_path=self.sidecar)
                self.assertEqual(bridge.mode, expected)
                bridge.close()

    def test_on_uses_rust_result(self):
        fake = FakeClient(result=(["RUST"], "\n"))
        bridge = RustChunkingBridge(python_chunking=self.module, mode="on", client=fake)
        self.assertEqual(bridge.split_text("任意文本", 5, 1), ["RUST"])
        self.assertEqual(bridge.stats["rust_ok"], 1)
        self.assertEqual(bridge.stats["python_calls"], 0)
        self.assertEqual(fake.calls, [("任意文本", 5, 1)])

    def test_on_matches_python_for_fixture_corpus(self):
        with RustChunkingBridge(python_chunking=self.module, mode="on", sidecar_path=self.sidecar) as bridge:
            for name, text, chunk_size, chunk_overlap in self.cases:
                with self.subTest(case=name):
                    self.assertEqual(
                        bridge.split_text(text, chunk_size, chunk_overlap),
                        self.python_chunks(text, chunk_size, chunk_overlap),
                    )
            stats = bridge.stats
        self.assertEqual(stats["rust_ok"], len(self.cases))
        self.assertEqual(stats["fallbacks"], 0)
        self.assertEqual(stats["python_calls"], 0)

    def test_shadow_returns_python_and_zero_diffs_on_fixture_corpus(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = Path(tmp) / "shadow.jsonl"
            with RustChunkingBridge(
                python_chunking=self.module,
                mode="shadow",
                sidecar_path=self.sidecar,
                shadow_log_path=log_path,
            ) as bridge:
                for name, text, chunk_size, chunk_overlap in self.cases:
                    with self.subTest(case=name):
                        self.assertEqual(
                            bridge.split_text(text, chunk_size, chunk_overlap),
                            self.python_chunks(text, chunk_size, chunk_overlap),
                        )
                stats = bridge.stats
            self.assertEqual(stats["shadow_checked"], len(self.cases))
            self.assertEqual(stats["shadow_diffs"], 0)
            self.assertEqual(stats["rust_errors"], 0)
            self.assertEqual(stats["python_calls"], len(self.cases))
            self.assertFalse(log_path.exists())

    def test_shadow_records_diff_but_returns_python(self):
        fake = FakeClient(result=(["WRONG"], "\n"))
        with tempfile.TemporaryDirectory() as tmp:
            log_path = Path(tmp) / "shadow.jsonl"
            bridge = RustChunkingBridge(
                python_chunking=self.module,
                mode="shadow",
                client=fake,
                shadow_log_path=log_path,
            )
            result = bridge.split_text("段落A内容\n\n段落B内容", 6, 3)
            self.assertEqual(result, ["段落A内容", "A内容段落B内容"])
            self.assertEqual(bridge.stats["shadow_checked"], 1)
            self.assertEqual(bridge.stats["shadow_diffs"], 1)
            events = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(events[-1]["event"], "shadow_diff")
            self.assertEqual(events[-1]["reasons"], ["chunks", "separator"])
            self.assertIn("input_sha256", events[-1])
            self.assertNotIn("段落A内容", json.dumps(events, ensure_ascii=False))

    def test_shadow_swallows_sidecar_error(self):
        fake = FakeClient(error=SidecarError("boom"))
        bridge = RustChunkingBridge(python_chunking=self.module, mode="shadow", client=fake)
        self.assertEqual(bridge.split_text("abc", 2, 0), ["ab", "c"])
        self.assertEqual(bridge.stats["rust_errors"], 1)
        self.assertEqual(bridge.stats["shadow_diffs"], 0)
        self.assertEqual(bridge.stats["fallbacks"], 0)

    def test_on_missing_sidecar_falls_back_without_leaking(self):
        missing = REPO_ROOT / "target" / "definitely-not-here" / "openfic-sidecar.exe"
        bridge = RustChunkingBridge(python_chunking=self.module, mode="on", sidecar_path=missing)
        self.assertEqual(bridge.split_text("abc", 2, 0), ["ab", "c"])
        self.assertEqual(bridge.stats["rust_errors"], 1)
        self.assertEqual(bridge.stats["fallbacks"], 1)
        self.assertEqual(bridge.stats["python_calls"], 1)
        bridge.close()

    def test_on_timeout_error_falls_back(self):
        fake = FakeClient(error=SidecarError("sidecar 响应超时(2.0s)"))
        bridge = RustChunkingBridge(python_chunking=self.module, mode="on", client=fake)
        self.assertEqual(bridge.split_text("abc", 2, 0), ["ab", "c"])
        self.assertEqual(bridge.stats["fallbacks"], 1)
        self.assertEqual(bridge.stats["python_calls"], 1)

    def test_pyo3_backend_matches_python_and_uses_pyo3_client(self):
        # 仅当本地已构建 .pyd 时运行；构造中的 backend=pyo3 应挂到 Pyo3Client
        from openfic_rust_bridge import Pyo3Client

        bridge = RustChunkingBridge(
            python_chunking=self.module,
            mode="on",
            backend="pyo3",
        )
        try:
            self.assertIsInstance(bridge._client, Pyo3Client)
        except AssertionError:
            raise unittest.SkipTest("pyo3 扩展未构建（见 tools/build_pyo3.ps1）；跳过该用例")

        with bridge:
            for name, text, chunk_size, chunk_overlap in self.cases:
                with self.subTest(case=name):
                    self.assertEqual(
                        bridge.split_text(text, chunk_size, chunk_overlap),
                        self.python_chunks(text, chunk_size, chunk_overlap),
                    )
            stats = bridge.stats
        self.assertEqual(stats["rust_ok"], len(self.cases))
        self.assertEqual(stats["fallbacks"], 0)
        self.assertEqual(stats["python_calls"], 0)

    def test_on_missing_pyo3_without_sidecar_falls_back_to_python(self):
        # pyo3 路径不存在且 sidecar 也缺失时，仍静默返回 Python 结果
        missing_pyo3 = REPO_ROOT / "target" / "definitely-not-here-pyo3" / "openfic_chunking_pyo3.pyd"
        missing_sidecar = REPO_ROOT / "target" / "definitely-not-here" / "openfic-sidecar.exe"
        bridge = RustChunkingBridge(
            python_chunking=self.module,
            mode="on",
            backend="pyo3",
            pyo3_module_path=missing_pyo3,
            sidecar_path=missing_sidecar,
        )
        # Pyo3Client 构造应失败 → 回退到 sidecar 客户端；chunk_split 再因文件缺失失败 → 回退 Python
        self.assertEqual(bridge.split_text("abc", 2, 0), ["ab", "c"])
        stats = bridge.stats
        self.assertEqual(stats["fallbacks"], 1)
        self.assertEqual(stats["python_calls"], 1)
        bridge.close()

    def test_pyo3_bridge_can_be_constructed_twice_in_same_process(self):
        # 回归：同进程二次加载 .pyd 不应失败或静默回退 sidecar
        from openfic_rust_bridge import Pyo3Client

        first = RustChunkingBridge(python_chunking=self.module, mode="on", backend="pyo3")
        second = RustChunkingBridge(python_chunking=self.module, mode="on", backend="pyo3")
        try:
            self.assertIsInstance(first._client, Pyo3Client)
            self.assertIsInstance(second._client, Pyo3Client)
            self.assertEqual(first.split_text("段落A内容\n\n段落B内容", 6, 3), ["段落A内容", "A内容段落B内容"])
            self.assertEqual(second.split_text("段落A内容\n\n段落B内容", 6, 3), ["段落A内容", "A内容段落B内容"])
        finally:
            first.close()
            second.close()

    def test_close_is_idempotent(self):
        bridge = RustChunkingBridge(python_chunking=self.module, mode="off")
        bridge.close()
        bridge.close()


if __name__ == "__main__":
    unittest.main()
