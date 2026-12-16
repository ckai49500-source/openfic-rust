# -*- coding: utf-8 -*-
"""SidecarSupervisor 真实进程监督单测（option A）：start/stop/restart 经真实 sidecar 子进程。

需要 debug sidecar 已构建（见 .tmp 冒烟/验收脚本同一路径）；测试内先经 runtime_status 触发 spawn 再取 pid。
"""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parents[1]
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from openfic_rust_bridge.runtime_shadow import SidecarSupervisor  # noqa: E402
from openfic_rust_bridge.sidecar_client import SidecarClient  # noqa: E402

REPO_ROOT = BRIDGE_DIR.parent


def _exe() -> Path:
    for profile in ("debug", "release"):
        cand = REPO_ROOT / "target" / profile / "openfic-sidecar.exe"
        if cand.exists():
            return cand
    return REPO_ROOT / "target" / "debug" / "openfic-sidecar.exe"


@unittest.skipUnless(_exe().exists(), "debug sidecar 未构建，跳过真实进程监督测试")
class SidecarSupervisorProcessTest(unittest.TestCase):
    def test_start_stop_restart_real_process(self):
        client = SidecarClient(str(_exe()), timeout=10.0)
        sup = SidecarSupervisor(client)
        try:
            started = sup.start()
            self.assertTrue(started["alive"])
            pid1 = started["pid"]
            self.assertIsInstance(pid1, int)
            stopped = sup.stop()
            self.assertFalse(client.is_alive())
            self.assertIsNone(client._proc)
            self.assertFalse(stopped["alive"])
            self.assertIsNone(stopped["pid"])
            self.assertFalse(sup.status()["alive"])
            restarted = sup.restart()
            self.assertTrue(restarted["alive"])
            self.assertEqual(restarted["restarts"], 1)
            self.assertIsInstance(restarted["pid"], int)
            self.assertNotEqual(restarted["pid"], pid1)
        finally:
            sup.shutdown()
            client.close()


if __name__ == '__main__':
    unittest.main()