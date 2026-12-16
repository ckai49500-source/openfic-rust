# -*- coding: utf-8 -*-
"""RuntimeShadowBridge 单测：off/shadow/on 与输入校验（不依赖原生模型/DB）。"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parents[1]
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from openfic_rust_bridge.runtime_shadow import RuntimeShadowBridge  # noqa: E402
from openfic_rust_bridge.sidecar_client import SidecarError  # noqa: E402


class FakeRustClient:
    def __init__(self, error=None):
        self.calls = []
        self.error = error

    def runtime_notify(self, params, timeout=None):
        self.calls.append(dict(params))
        if self.error is not None:
            raise self.error
        return {"job_id": params.get("job_id", ""), "notifications": len(self.calls), "elapsed_ms": 1.0}

    def runtime_status(self, params=None, timeout=None):
        return {"ready": True, "notifications": len(self.calls), "events": 0, "elapsed_ms": 1.0}


class RuntimeShadowBridgeTest(unittest.TestCase):
    def test_off_uses_python_only(self):
        seen = []
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="off", client=FakeRustClient())
        bridge.notify("job-1")
        self.assertEqual(seen, ["job-1"])
        self.assertEqual(bridge.stats["rust_ok"], 0)
        self.assertEqual(bridge.stats["python_notifies"], 1)

    def test_shadow_notifies_both_sides(self):
        seen = []
        fake = FakeRustClient()
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="shadow", client=fake)
        bridge.notify("job-2")
        self.assertEqual(seen, ["job-2"])
        self.assertEqual(fake.calls, [{"job_id": "job-2"}])
        self.assertEqual(bridge.stats["shadow_checked"], 1)

    def test_shadow_swallows_rust_error(self):
        seen = []
        bridge = RuntimeShadowBridge(
            python_notify=seen.append, mode="shadow",
            client=FakeRustClient(error=SidecarError("sidecar down")),
        )
        bridge.notify("job-3")  # 不抛异常
        self.assertEqual(seen, ["job-3"])
        self.assertEqual(bridge.stats["rust_errors"], 1)

    def test_on_uses_rust_first(self):
        seen = []
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="on", client=FakeRustClient())
        bridge.notify("job-4")
        self.assertEqual(seen, [])
        self.assertEqual(bridge.stats["rust_ok"], 1)

    def test_on_error_falls_back_to_python(self):
        seen = []
        bridge = RuntimeShadowBridge(
            python_notify=seen.append, mode="on",
            client=FakeRustClient(error=SidecarError("sidecar down")),
        )
        bridge.notify("job-5")
        self.assertEqual(seen, ["job-5"])
        self.assertEqual(bridge.stats["fallbacks"], 1)

    def test_empty_job_id_rejected_before_any_backend(self):
        seen = []
        fake = FakeRustClient()
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="on", client=fake)
        with self.assertRaises(ValueError):
            bridge.notify("   ")
        self.assertEqual(seen, [])
        self.assertEqual(fake.calls, [])

    def test_status_off_short_circuits(self):
        bridge = RuntimeShadowBridge(python_notify=lambda job_id: None, mode="off", client=FakeRustClient())
        self.assertEqual(bridge.status(), {"ready": False, "mode": "off"})

    def test_unknown_mode_normalizes_to_off(self):
        seen = []
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="bogus", client=FakeRustClient())
        self.assertEqual(bridge.mode, "off")
        bridge.notify("job-6")
        self.assertEqual(seen, ["job-6"])


if __name__ == '__main__':
    unittest.main()