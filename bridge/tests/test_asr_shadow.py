# -*- coding: utf-8 -*-
"""AsrShadowBridge 单测：off/shadow/on 与输入校验（不依赖原生模型）。"""

from __future__ import annotations

import base64
import sys
import unittest
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parents[1]
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from openfic_rust_bridge.asr_shadow import AsrShadowBridge, validate_pcm_base64  # noqa: E402
from openfic_rust_bridge.sidecar_client import SidecarError  # noqa: E402


def _params(language="auto", pcm=b"\x00\x00" * 512):
    return {
        "language": language,
        "model_path": "/missing/model.onnx",
        "tokens_path": "/missing/tokens.txt",
        "vad_path": "/missing/vad.onnx",
        "pcm_base64": base64.b64encode(pcm).decode("ascii"),
    }


class FakeRustClient:
    def __init__(self, text="RUST", error=None):
        self.calls = []
        self.text = text
        self.error = error
        self.closed = False

    def asr_transcribe(self, params, timeout=None):
        self.calls.append(dict(params))
        if self.error is not None:
            raise self.error
        return {"text": self.text, "elapsed_ms": 1.0, "audio_seconds": 0.032, "segments": 1}

    def asr_status(self, params, timeout=None):
        return {"ready": False, "model_exists": False, "tokens_exists": False, "vad_exists": False, "version": "fake"}

    def close(self):
        self.closed = True


def _python(text="PY"):
    def fn(params):
        return text

    return fn


class AsrShadowBridgeTest(unittest.TestCase):
    def test_off_uses_python_only(self):
        fake = FakeRustClient(error=AssertionError("off 不应调用 Rust"))
        bridge = AsrShadowBridge(_python("你好"), mode="off", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好")
        self.assertEqual(fake.calls, [])
        self.assertEqual(bridge.stats["python_calls"], 1)

    def test_on_uses_rust_result(self):
        fake = FakeRustClient(text="你好世界")
        bridge = AsrShadowBridge(_python("你好"), mode="on", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好世界")
        self.assertEqual(bridge.stats["rust_ok"], 1)
        self.assertEqual(bridge.stats["python_calls"], 0)

    def test_shadow_same_text_no_diff(self):
        fake = FakeRustClient(text="你好")
        bridge = AsrShadowBridge(_python("你好"), mode="shadow", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好")
        stats = bridge.stats
        self.assertEqual(stats["shadow_checked"], 1)
        self.assertEqual(stats["shadow_diffs"], 0)

    def test_shadow_diff_returns_python_text(self):
        fake = FakeRustClient(text="不同")
        bridge = AsrShadowBridge(_python("你好"), mode="shadow", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好")
        self.assertEqual(bridge.stats["shadow_diffs"], 1)

    def test_shadow_swallows_rust_error(self):
        fake = FakeRustClient(error=SidecarError("boom"))
        bridge = AsrShadowBridge(_python("你好"), mode="shadow", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好")
        self.assertEqual(bridge.stats["rust_errors"], 1)

    def test_on_error_falls_back_to_python(self):
        fake = FakeRustClient(error=SidecarError("超时"))
        bridge = AsrShadowBridge(_python("你好"), mode="on", client=fake)
        self.assertEqual(bridge.transcribe(_params()), "你好")
        self.assertEqual(bridge.stats["fallbacks"], 1)
        self.assertEqual(bridge.stats["python_calls"], 1)

    def test_invalid_language_rejected_before_any_backend(self):
        fake = FakeRustClient()
        bridge = AsrShadowBridge(_python(), mode="on", client=fake)
        with self.assertRaises(ValueError):
            bridge.transcribe(_params(language="fr"))
        self.assertEqual(fake.calls, [])

    def test_odd_bytes_and_bad_base64_rejected(self):
        with self.assertRaises(ValueError):
            validate_pcm_base64(base64.b64encode(b"\x00").decode("ascii"))
        with self.assertRaises(ValueError):
            validate_pcm_base64("!!!not-base64!!!")
        with self.assertRaises(ValueError):
            validate_pcm_base64(base64.b64encode(b"\x00\x00" * (16000 * 300 + 1)).decode("ascii"))

    def test_status_off_short_circuits(self):
        fake = FakeRustClient()
        bridge = AsrShadowBridge(_python(), mode="off", client=fake)
        status = bridge.status(_params())
        self.assertEqual(status["ready"], False)
        self.assertEqual(status["note"], "mode_off")


if __name__ == "__main__":
    unittest.main()
