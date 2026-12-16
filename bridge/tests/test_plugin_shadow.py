# -*- coding: utf-8 -*-
"""PluginSandboxBridge 单测（假客户端）。"""
from __future__ import annotations
import sys, unittest
from pathlib import Path
BRIDGE_DIR = Path(__file__).resolve().parents[1]
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))
from openfic_rust_bridge.plugin_shadow import PluginSandboxBridge
from openfic_rust_bridge.sidecar_client import SidecarError
MANIFEST = {"id": "demo", "name": "Demo", "version": "1.0.0", "api_version": 1, "entry": "main.py", "capabilities": ["storage"]}

class FakeClient:
    def __init__(self, deny=False, fail=False):
        self.deny = deny; self.fail = fail; self.calls = []
    def plugin_validate(self, manifest_json, timeout=None):
        self.calls.append(("validate", manifest_json))
        if self.fail: raise SidecarError("sidecar down")
        if self.deny: raise SidecarError("sidecar 错误 capability_denied: secrets")
        return {"plugin_id": "demo", "valid": True, "entry_kind": "python"}
    def plugin_invoke(self, params, timeout=None):
        self.calls.append(("invoke", dict(params)))
        if self.fail: raise SidecarError("sidecar down")
        if self.deny: raise SidecarError("sidecar 错误 capability_denied: secrets")
        return {"plugin_id": params["plugin_id"], "result": {"ok": True}, "elapsed_ms": 1.0}
    def plugin_supervise(self, params, timeout=None):
        return {"plugin_id": params["plugin_id"], "action": params["action"], "alive": True, "restarts": 0}
    def plugin_audit(self, params, timeout=None):
        return {"records": []}
    def close(self): pass

class PluginSandboxBridgeTest(unittest.TestCase):
    def test_off_python_only(self):
        seen = []
        b = PluginSandboxBridge(python_validate=lambda m: seen.append(m) or {"valid": True}, mode="off", client=FakeClient())
        self.assertTrue(b.validate(MANIFEST)["valid"]); self.assertEqual(len(seen), 1); self.assertEqual(b.stats["rust_ok"], 0)
    def test_shadow_both_sides(self):
        seen = []
        fake = FakeClient()
        b = PluginSandboxBridge(python_validate=lambda m: seen.append(m) or {"valid": True}, mode="shadow", client=fake)
        self.assertTrue(b.validate(MANIFEST)["valid"]); self.assertEqual(b.stats["shadow_checked"], 1); self.assertEqual(len(fake.calls), 1)
    def test_on_rust_first(self):
        b = PluginSandboxBridge(python_validate=lambda m: {"valid": False}, mode="on", client=FakeClient())
        self.assertTrue(b.validate(MANIFEST)["valid"]); self.assertEqual(b.stats["rust_ok"], 1)
    def test_on_denied_not_fallback(self):
        seen = []
        b = PluginSandboxBridge(python_validate=lambda m: seen.append(m), mode="on", client=FakeClient(deny=True))
        with self.assertRaises(SidecarError): b.validate(MANIFEST)
        self.assertEqual(seen, []); self.assertEqual(b.stats["rust_denied"], 1)
    def test_on_transport_fallback(self):
        seen = []
        b = PluginSandboxBridge(python_validate=lambda m: seen.append(m) or {"valid": True}, mode="on", client=FakeClient(fail=True))
        self.assertTrue(b.validate(MANIFEST)["valid"]); self.assertEqual(b.stats["fallbacks"], 1)
    def test_invoke_empty_rejected(self):
        b = PluginSandboxBridge(python_invoke=lambda *a: {}, mode="on", client=FakeClient())
        with self.assertRaises(ValueError): b.invoke("", "storage", {})
        with self.assertRaises(ValueError): b.invoke("demo", "", {})
    def test_unknown_mode_off(self):
        b = PluginSandboxBridge(python_validate=lambda m: {"valid": True}, mode="bogus", client=FakeClient())
        self.assertEqual(b.mode, "off"); self.assertTrue(b.validate(MANIFEST)["valid"])
    def test_supervise_and_audit(self):
        b = PluginSandboxBridge(python_invoke=lambda *a: {}, mode="on", client=FakeClient())
        self.assertTrue(b.supervise("demo", "status")["alive"]); self.assertEqual(b.audit("demo")["records"], [])

if __name__ == '__main__':
    unittest.main()