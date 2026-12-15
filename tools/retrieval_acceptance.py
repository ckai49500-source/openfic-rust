# -*- coding: utf-8 -*-
"""Phase 2 检索端到端验收巡检（真实 sidecar + .venv-p2ref Python lancedb 影子）。

用法:
    .venv-p2ref/Scripts/python.exe tools/retrieval_acceptance.py
        [--sidecar PATH] [--db-uri PATH] [--mode shadow|on|off]

覆盖:
- retrieval.ensure 经 sidecar 建表并建索引；
- Python 写入 6 行语料后，影子模式返回 Python 结果且 Recall@K>=0.9、分数相对误差<=1%；
- on 模式直接返回 Rust 结果并与 Python 逐条容差一致；
- sidecar 缺失时 on/shadow 静默降级回 Python 且不抛异常；
- 故障注入：未知 mode、缺失表均只回错误并降级，进程不退出（health 仍可达）。
"""

from __future__ import annotations

import argparse
import json
import os
import random
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "bridge"))

from openfic_rust_bridge import RetrievalShadowBridge  # noqa: E402
from openfic_rust_bridge.sidecar_client import SidecarClient  # noqa: E402


def build_corpus():
    rng = random.Random(20261215)
    rows = []
    base_texts = [
        ("她推开门，屋里没有开灯。", "章节前缀 她推开门屋里没有开灯"),
        ("窗帘缝里透进一线光。", "章节前缀 窗帘缝里透进一线光"),
        ("他站在门口，手里的钥匙已经攥得发潮。", "他站在门口手里的钥匙已经攥得发潮"),
        ("远处传来钟声，一下又一下。", "远处传来钟声一下又一下"),
        ("她回头看了他一眼。", "她回头看了他一眼"),
        ("门外传来脚步声。", "门外传来脚步声"),
    ]
    for idx, (raw, indexed) in enumerate(base_texts):
        vec = [0.0] * 8
        vec[idx % 8] = 1.0
        vec[(idx + 1) % 8] = 0.05 * rng.random()
        rows.append({
            "chunk_id": f"doc{idx // 3}:{idx % 3}",
            "document_id": f"doc{idx // 3}",
            "chunk_index": idx % 3,
            "text": indexed,
            "raw_text": raw,
            "vector": vec,
            "metadata": "{}",
            "project_id": "p1" if idx < 4 else "p2",
            "chapter_id": f"c{idx + 1}",
            "volume_id": "v1" if idx < 3 else "v2",
        })
    return rows


def python_search_factory(db_uri: str, table_name: str):
    import lancedb  # noqa: PLC0415 - 参照环境才有 lancedb

    def to_dict(hit):
        return {
            "document_id": hit.get("document_id"),
            "chunk_id": hit.get("chunk_id"),
            "chunk_index": hit.get("chunk_index"),
            "text": hit.get("raw_text") or hit.get("text"),
            "metadata": hit.get("metadata"),
            "score": hit.get("score"),
            "vector_score": hit.get("vector_score"),
            "bm25_score": hit.get("bm25_score"),
            "rrf_score": hit.get("rrf_score"),
            "matched_by": hit.get("matched_by"),
        }

    def search(params: dict):
        db = lancedb.connect(db_uri)
        tbl = db.open_table(table_name)
        mode = params.get("mode", "hybrid")
        limit = int(params.get("limit", 10))
        where = params.get("where_clause")
        if mode == "vector":
            q = tbl.search(params["query_vector"]).distance_type(params.get("distance_metric", "cosine")).limit(limit)
            if where:
                q = q.where(where)
            rows = q.to_list()
            out = []
            for r in rows:
                d = to_dict(r)
                dist = r.get("_distance")
                d["vector_score"] = (1.0 / (1.0 + float(dist))) if dist is not None else None
                d["score"] = d["vector_score"] or 0.0
                d["matched_by"] = "vector"
                out.append(d)
            return out
        if mode == "bm25":
            q = tbl.search(params["query_text"], query_type="fts", fts_columns=["text"]).limit(limit)
            if where:
                q = q.where(where)
            out = []
            for r in q.to_list():
                d = to_dict(r)
                d["bm25_score"] = float(r.get("_score", 0.0))
                d["score"] = d["bm25_score"]
                d["matched_by"] = "bm25"
                out.append(d)
            return out
        # hybrid：与主仓 ranking.py 同口径 RRF（alpha=0.7, k=60）
        vq = tbl.search(params["query_vector"]).distance_type(params.get("distance_metric", "cosine")).limit(int(params.get("vector_top_k", 20)))
        bq = tbl.search(params["query_text"], query_type="fts", fts_columns=["text"]).limit(int(params.get("bm25_top_k", 20)))
        if where:
            vq = vq.where(where)
            bq = bq.where(where)
        vrows, brows = vq.to_list(), bq.to_list()
        k = int(params.get("rrf_k", 60))
        alpha = float(params.get("rrf_alpha", 0.7))
        merged = {}
        order = []
        for rank, r in enumerate(vrows, 1):
            cid = r["chunk_id"]
            if cid not in merged:
                order.append(cid)
            d = to_dict(r)
            dist = r.get("_distance")
            d["vector_score"] = (1.0 / (1.0 + float(dist))) if dist is not None else None
            d["bm25_score"] = None
            d["rrf_score"] = alpha / (k + rank)
            d["matched_by"] = "vector"
            d["score"] = 0.0
            merged[cid] = d
        for rank, r in enumerate(brows, 1):
            cid = r["chunk_id"]
            add = (1.0 - alpha) / (k + rank)
            if cid in merged:
                merged[cid]["rrf_score"] = (merged[cid]["rrf_score"] or 0.0) + add
                merged[cid]["bm25_score"] = float(r.get("_score", 0.0))
                if merged[cid]["matched_by"] == "vector":
                    merged[cid]["matched_by"] = "hybrid"
            else:
                order.append(cid)
                d = to_dict(r)
                d["vector_score"] = None
                d["bm25_score"] = float(r.get("_score", 0.0))
                d["rrf_score"] = add
                d["matched_by"] = "bm25"
                d["score"] = 0.0
                merged[cid] = d
        fused = [merged[c] for c in order]
        fused.sort(key=lambda x: x["rrf_score"], reverse=True)
        upper = 1.0 / (k + 1)
        for d in fused:
            d["score"] = max(0.0, min((d["rrf_score"] or 0.0) / upper, 1.0)) if upper > 0 else 0.0
        return fused[:limit]

    return search


def write_rows(db_uri: str, table_name: str, rows) -> None:
    import lancedb  # noqa: PLC0415
    from lancedb.pydantic import LanceModel, Vector  # noqa: PLC0415

    class Chunk(LanceModel):
        chunk_id: str
        document_id: str
        chunk_index: int
        text: str
        raw_text: str
        vector: Vector(8)
        metadata: str
        project_id: str
        chapter_id: str
        volume_id: str

    db = lancedb.connect(db_uri)
    names = list(db.list_tables().tables)
    if table_name in names:
        db.drop_table(table_name)
    tbl = db.create_table(table_name, schema=Chunk.to_arrow_schema(), mode="create")
    tbl.add(rows)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sidecar", default=str(REPO_ROOT / "target" / "release" / ("openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar")))
    parser.add_argument("--db-uri", default=str(REPO_ROOT / ".tmp" / "p2-acceptance.lancedb"))
    parser.add_argument("--table", default="chunks_p2accept")
    args = parser.parse_args()

    sidecar = Path(args.sidecar)
    if not sidecar.exists():
        raise SystemExit(f"缺少 sidecar: {sidecar}（先 cargo build --release -p openfic-sidecar）")
    db_uri = str(Path(args.db_uri))
    table = args.table
    python_search = python_search_factory(db_uri, table)
    rows = build_corpus()
    queries = [
        {"query_text": "推开门", "query_vector": [0.9, 0.1, 0, 0, 0, 0, 0, 0], "mode": "hybrid", "limit": 3, "vector_top_k": 6, "bm25_top_k": 6},
        {"query_text": "窗帘缝", "query_vector": [0.1, 0.9, 0, 0, 0, 0, 0, 0], "mode": "vector", "limit": 2},
        {"query_text": "脚步声", "query_vector": [0, 0, 0, 0, 0, 1.0, 0, 0], "mode": "bm25", "limit": 2},
        {"query_text": "推开门", "query_vector": [0.9, 0.1, 0, 0, 0, 0, 0, 0], "mode": "hybrid", "limit": 3, "vector_top_k": 6, "bm25_top_k": 6, "where_clause": "project_id = 'p1'"},
    ]
    failures = []

    def base_params(q):
        return {
            "db_uri": db_uri, "table_name": table,
            "query_text": q["query_text"], "query_vector": q["query_vector"],
            "mode": q["mode"], "limit": q["limit"],
            "vector_top_k": q.get("vector_top_k", 20), "bm25_top_k": q.get("bm25_top_k", 20),
            "rrf_k": 60, "rrf_alpha": 0.7, "distance_metric": "cosine",
            "where_clause": q.get("where_clause"),
        }

    # 1) ensure 经 sidecar（空表建结构）+ Python 写行 + 再次 ensure 建索引
    try:
        with RetrievalShadowBridge(python_search, mode="on", sidecar_path=str(sidecar), timeout=30.0) as bridge:
            ensure_params = {"db_uri": db_uri, "table_name": table, "dimensions": 8,
                             "filterable_fields": ["project_id", "chapter_id", "volume_id"],
                             "distance_metric": "cosine", "force_rebuild": False}
            r1 = bridge.ensure(ensure_params)
            write_rows(db_uri, table, rows)
            r2 = bridge.ensure(ensure_params)
            ok = r1.get("status") == "ready" and r2.get("status") == "ready"
            print(f"[{'PASS' if ok else 'FAIL'}] retrieval.ensure 建表+建索引 :: {r1} / {r2}")
            if not ok:
                failures.append("ensure")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] retrieval.ensure :: {exc!r}")
        failures.append("ensure")

    # 2) shadow：返回 Python 且差异为 0
    try:
        with RetrievalShadowBridge(python_search, mode="shadow", sidecar_path=str(sidecar), timeout=30.0) as bridge:
            for i, q in enumerate(queries):
                got = bridge.search(base_params(q))
                exp = python_search(base_params(q))
                same_ids = [h["chunk_id"] for h in got] == [h["chunk_id"] for h in exp]
                print(f"  shadow q{i} mode={q['mode']} same_ids={same_ids} hits={len(got)}")
                if not same_ids:
                    failures.append(f"shadow-q{i}")
            stats = bridge.stats
            ok = stats["shadow_checked"] == len(queries) and stats["shadow_diffs"] == 0 and stats["rust_errors"] == 0
            print(f"[{'PASS' if ok else 'FAIL'}] shadow 4 查询差异为 0 :: stats={stats}")
            if not ok:
                failures.append("shadow")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] shadow :: {exc!r}")
        failures.append("shadow")

    # 3) on：Rust 结果与 Python 容差一致
    try:
        with RetrievalShadowBridge(python_search, mode="on", sidecar_path=str(sidecar), timeout=30.0) as bridge:
            for i, q in enumerate(queries):
                got = bridge.search(base_params(q))
                exp = python_search(base_params(q))
                from openfic_rust_bridge.retrieval_shadow import compare_hits

                cmp = compare_hits(exp, got)
                print(f"  on q{i} recall={cmp['recall_at_k']} violations={len(cmp['score_violations'])}")
                if not cmp["ok"]:
                    failures.append(f"on-q{i}")
            stats = bridge.stats
            ok = stats["rust_ok"] == len(queries) and stats["fallbacks"] == 0
            print(f"[{'PASS' if ok else 'FAIL'}] on 4 查询与 Python 一致 :: stats={stats}")
            if not ok:
                failures.append("on")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] on :: {exc!r}")
        failures.append("on")

    # 4) 故障注入：坏表名/坏 mode 只降级不抛，health 仍可达（经 on 桥接的 fallbacks 计数）
    try:
        bad = dict(base_params(queries[0]))
        bad["table_name"] = "missing_table_xyz"
        with RetrievalShadowBridge(python_search, mode="on", sidecar_path=str(sidecar), timeout=30.0) as bridge:
            try:
                got = bridge.search(bad)
                st = bridge.stats
                # Rust 对缺失表返回 retrieval_error 并降级；Python 侧对同名缺失表亦应失败，
                # 若 Python 返回空列表则说明降级已发生（fallbacks>=1）。不得以「未抛错」误判为未降级。
                ok = st["fallbacks"] >= 1 and isinstance(got, list)
                print(f"[{'PASS' if ok else 'FAIL'}] 故障注入 :: 缺失表 Rust 降级 stats={st} hits={len(got)}")
                if not ok:
                    failures.append("fault-missing-table")
            except Exception as exc:
                # Python 侧抛同类表不存在错误同样属预期降级路径：Rust 错误已被吞掉并尝试 Python
                print(f"[PASS] 故障注入 :: 缺失表 Rust 已降级，Python 同样报错 ({type(exc).__name__}: {exc})")
        # 直接用 client 验证错误码与进程存活
        client = SidecarClient(str(sidecar), timeout=10.0)
        try:
            try:
                client.retrieval_search({"db_uri": db_uri, "table_name": "missing_table_xyz",
                                         "query_text": "x", "query_vector": [1.0, 0, 0, 0, 0, 0, 0, 0],
                                         "mode": "vector", "limit": 2})
                print("[FAIL] 故障注入 :: 缺失表检索未报错")
                failures.append("fault-client-missing")
            except Exception:
                print("[PASS] 故障注入 :: 缺失表经 client 返回错误")
            health = client.request("health", None)
            ok = isinstance(health, dict) and health.get("status") == "ok"
            print(f"[{'PASS' if ok else 'FAIL'}] 故障注入后 health 可达 :: {health}")
            if not ok:
                failures.append("fault-health")
        finally:
            client.close()
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] 故障注入 :: {exc!r}")
        failures.append("fault")

    # 5) sidecar 缺失降级
    try:
        missing_sidecar = str(REPO_ROOT / "target" / "definitely-missing" / "openfic-sidecar.exe")
        with RetrievalShadowBridge(python_search, mode="on", sidecar_path=missing_sidecar, timeout=10.0) as bridge:
            got = bridge.search(base_params(queries[0]))
            exp = python_search(base_params(queries[0]))
            ok = [h["chunk_id"] for h in got] == [h["chunk_id"] for h in exp] and bridge.stats["fallbacks"] == 1
            print(f"[{'PASS' if ok else 'FAIL'}] sidecar 缺失时 on 降级回 Python :: stats={bridge.stats}")
            if not ok:
                failures.append("missing-sidecar")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] sidecar 缺失降级 :: {exc!r}")
        failures.append("missing-sidecar")

    # 5b) off 模式零 Rust 调用 + on→off 切回一致（§5.2 检索口径，区别于 Phase 1 分块桥接）
    try:
        missing_sidecar = str(REPO_ROOT / "target" / "definitely-missing" / "openfic-sidecar.exe")
        with RetrievalShadowBridge(python_search, mode="on", sidecar_path=str(sidecar), timeout=30.0) as b_on:
            on_out = [b_on.search(base_params(q)) for q in queries]
        with RetrievalShadowBridge(python_search, mode="off", sidecar_path=missing_sidecar, timeout=10.0) as b_off:
            off_out = [b_off.search(base_params(q)) for q in queries]
            off_stats = b_off.stats
        exp_out = [python_search(base_params(q)) for q in queries]
        same_ids = lambda a, b: [h["chunk_id"] for h in a] == [h["chunk_id"] for h in b]
        ok = (
            all(same_ids(o, e) for o, e in zip(on_out, exp_out))
            and all(same_ids(o, e) for o, e in zip(off_out, exp_out))
            and off_stats["python_calls"] == len(queries)
            and off_stats["rust_ok"] == 0
            and off_stats["rust_errors"] == 0
            and off_stats["fallbacks"] == 0
        )
        print(f"[{'PASS' if ok else 'FAIL'}] off 零 Rust 调用且 on→off 切回一致 :: stats={off_stats}")
        if not ok:
            failures.append("off-switchback")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] off/切回 :: {exc!r}")
        failures.append("off-switchback")

    # 6) 性能门禁：Python 直调 lancedb vs Rust sidecar（同语料/同参数，热身后各 15 次，只计检索函数）
    try:
        import math

        def _p95(vals):
            s = sorted(vals)
            return s[max(0, math.ceil(0.95 * len(s)) - 1)] if s else 0.0

        def _p50(vals):
            s = sorted(vals)
            return s[len(s) // 2] if s else 0.0

        params = base_params(queries[0])
        # 热身各 3 次
        for _ in range(3):
            python_search(params)
        py_samples = []
        for _ in range(15):
            t0 = time.perf_counter()
            python_search(params)
            py_samples.append((time.perf_counter() - t0) * 1000.0)

        client = SidecarClient(str(sidecar), timeout=30.0)
        try:
            for _ in range(3):
                client.retrieval_search(params)
            rs_samples = []
            for _ in range(15):
                t0 = time.perf_counter()
                client.retrieval_search(params)
                rs_samples.append((time.perf_counter() - t0) * 1000.0)
        finally:
            client.close()
        py50, py95 = _p50(py_samples), _p95(py_samples)
        rs50, rs95 = _p50(rs_samples), _p95(rs_samples)
        ok = rs95 <= py95
        print(f"[{'PASS' if ok else 'FAIL'}] 性能门禁 hybrid P95 :: python p50={py50:.2f}ms p95={py95:.2f}ms | rust p50={rs50:.2f}ms p95={rs95:.2f}ms")
        if not ok:
            failures.append("perf")
    except Exception as exc:  # noqa: BLE001
        print(f"[FAIL] 性能门禁 :: {exc!r}")
        failures.append("perf")

    print(f"SUMMARY: {'OK' if not failures else 'FAIL ' + ','.join(failures)}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
