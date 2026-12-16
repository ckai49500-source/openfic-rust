# -*- coding: utf-8 -*-
"""RuntimeShadowBridge / RuntimeStdioTransport 单测：off/shadow/on、Transport 同签名、看门狗观测。

不依赖 pyzmq/loguru/DB：用假 Rust 客户端与本地队列验证透传计数、序比对与降级。
"""

from __future__ import annotations

import asyncio
import sys
import unittest
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parents[1]
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from openfic_rust_bridge.runtime_shadow import (  # noqa: E402
    BackgroundEventMessage,
    JobNotification,
    RuntimeShadowBridge,
    RuntimeStdioTransport,
)
from openfic_rust_bridge.sidecar_client import SidecarError  # noqa: E402


class FakeRustClient:
    def __init__(self, error=None):
        self.calls = []
        self.events = []
        self.error = error
        self._proc = object()  # 非 None 仅表示“已 spawn”；reset 后置 None
        self.resets = 0

    @property
    def pid(self):
        return 4242 if self._proc is not None else None

    def is_alive(self):
        return self._proc is not None

    def reset(self):
        self.resets += 1
        self._proc = None

    def request(self, method, params, timeout=None):
        if method == "runtime.status":
            if self._proc is None:
                self._proc = object()
            return {"ready": True, "notifications": len(self.calls), "events": len(self.events), "elapsed_ms": 1.0}
        raise AssertionError(f"unexpected method {method}")

    def runtime_notify(self, params, timeout=None):
        self.calls.append(dict(params))
        if self.error is not None:
            raise self.error
        return {"job_id": params.get("job_id", ""), "notifications": len(self.calls), "elapsed_ms": 1.0}

    def runtime_event(self, params, timeout=None):
        self.events.append(dict(params))
        if self.error is not None:
            raise self.error
        return {"events": len(self.events), "elapsed_ms": 1.0}

    def runtime_supervise(self, params, timeout=None):
        action = params.get("action", "")
        return {"action": action, "alive": action != "stop", "restarts": 1 if action == "restart" else 0, "elapsed_ms": 1.0}

    def runtime_watchdog_scan(self, params, timeout=None):
        now = int(params.get("now_unix_ms") or 0)
        expired = [j["job_id"] for j in params.get("jobs", [])
                   if j.get("status") == "running"
                   and int(j.get("lease_expires_at_unix_ms") or 0) > 0
                   and now > 0 and int(j.get("lease_expires_at_unix_ms") or 0) < now]
        running = sum(1 for j in params.get("jobs", []) if j.get("status") == "running")
        return {"expired_job_ids": expired, "running": running, "concurrency_limited": running > 1, "elapsed_ms": 1.0}

    def runtime_status(self, params=None, timeout=None):
        return {"ready": True, "notifications": len(self.calls), "events": len(self.events), "elapsed_ms": 1.0}

    def close(self):
        pass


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
        self.assertEqual(bridge.stats["shadow_diffs"], 0)

    def test_shadow_swallows_rust_error_and_counts_diff(self):
        seen = []
        bridge = RuntimeShadowBridge(
            python_notify=seen.append, mode="shadow",
            client=FakeRustClient(error=SidecarError("sidecar down")),
        )
        bridge.notify("job-3")
        self.assertEqual(seen, ["job-3"])
        self.assertEqual(bridge.stats["rust_errors"], 1)
        self.assertEqual(bridge.stats["shadow_diffs"], 1)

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
        self.assertEqual(bridge.status(), {"ready": False, "mode": "off", "alive": False})

    def test_unknown_mode_normalizes_to_off(self):
        seen = []
        bridge = RuntimeShadowBridge(python_notify=seen.append, mode="bogus", client=FakeRustClient())
        self.assertEqual(bridge.mode, "off")
        bridge.notify("job-6")
        self.assertEqual(seen, ["job-6"])

    def test_shadow_event_passthrough_counts_and_order(self):
        seen = []
        fake = FakeRustClient()
        bridge = RuntimeShadowBridge(python_notify=lambda j: None, mode="shadow",
                                      client=fake, python_event=seen.append)
        bridge.publish_event({"type": "job_started", "job_id": "job-e1", "payload": {"a": 1}})
        bridge.publish_event({"type": "job_succeeded", "job_id": "job-e1", "payload": {}})
        self.assertEqual(len(seen), 2)
        self.assertEqual(len(fake.events), 2)
        self.assertEqual(bridge.stats["shadow_events_checked"], 2)
        self.assertEqual(bridge.stats["shadow_event_diffs"], 0)

    def test_supervise_restart_reports_alive(self):
        bridge = RuntimeShadowBridge(python_notify=lambda j: None, mode="on", client=FakeRustClient())
        resp = bridge.supervise("restart")
        self.assertTrue(resp["alive"])
        self.assertEqual(resp["restarts"], 1)

    def test_watchdog_scan_detects_expired_only(self):
        bridge = RuntimeShadowBridge(python_notify=lambda j: None, mode="on", client=FakeRustClient())
        resp = bridge.watchdog_scan([
            {"job_id": "a", "status": "running", "lease_expires_at_unix_ms": 1000},
            {"job_id": "b", "status": "running", "lease_expires_at_unix_ms": 9000},
            {"job_id": "c", "status": "pending", "lease_expires_at_unix_ms": 1000},
        ], now_unix_ms=2000)
        self.assertEqual(resp["expired_job_ids"], ["a"])
        self.assertTrue(resp["concurrency_limited"])

    def test_transport_same_signature_roundtrip(self):
        async def run() -> None:
            seen: list[dict] = []
            fake = FakeRustClient()
            bridge = RuntimeShadowBridge(python_notify=lambda j: None, mode="shadow",
                                          client=fake, python_event=seen.append)
            transport = RuntimeStdioTransport(bridge)
            await transport.start()
            await transport.notify_job(JobNotification(job_id="job-t1"))
            got = await transport.receive_job(timeout_ms=1000)
            self.assertIsNotNone(got)
            self.assertEqual(got.job_id, "job-t1")
            await transport.publish_event(
                BackgroundEventMessage(
                    type="job_started", job_id="job-t1", job_type="chapter_export",
                    item_id=None, item_type=None, subject_type=None, subject_id=None,
                    payload={"k": 1}, created_at="2026-12-16T00:00:00Z",
                )
            )
            ev = await transport.receive_event(timeout_ms=1000)
            self.assertIsNotNone(ev)
            self.assertEqual(ev.type, "job_started")
            self.assertEqual(len(seen), 1)
            self.assertEqual(len(fake.events), 1)
            await transport.stop()

        asyncio.run(run())


if __name__ == '__main__':
    unittest.main()