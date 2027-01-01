#!/usr/bin/env python3
"""Verify field query + FTS search (night slice 8).

Starts jm-daemon standalone on a temp data dir, seeds documents
through the data API, and checks: every where operator, nested
paths, orderBy/paging/count, injection attempts, FTS Chinese /
English / short-term search, index sync on update/delete,
legacy-DB backfill, and a 10k-document timing probe.
"""
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target/debug/jm-daemon")
PORT = 18787
BASE = f"http://127.0.0.1:{PORT}"

failures = []


def check(name, cond, extra=""):
    print(("PASS " if cond else "FAIL ") + name + (f" {extra}" if extra else ""))
    if not cond:
        failures.append(name)


def req(method, path, body=None, token=None):
    r = urllib.request.Request(BASE + path, method=method)
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        r.add_header("content-type", "application/json")
    if token:
        r.add_header("authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(r, data, timeout=30) as resp:
            raw = resp.read()
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw.decode(errors="replace")


def start_daemon(data_dir):
    proc = subprocess.Popen(
        [BIN, "--addr", f"127.0.0.1:{PORT}", "--data-dir", data_dir,
         "--apps-dir", os.path.join(ROOT, "apps")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            status, _ = req("GET", "/health")
            if status == 200:
                return proc
        except Exception:
            pass
        time.sleep(0.1)
    proc.kill()
    raise RuntimeError("daemon did not start")


def main():
    data_dir = tempfile.mkdtemp(prefix="jm-query-")
    proc = start_daemon(data_dir)
    try:
        token = open(os.path.join(data_dir, "master-token")).read().strip()
        proj = "/api/projects/crm/collections/customers"
        docs = [
            {"id": "a", "name": "张三", "amount": 150, "status": "已成交",
             "addr": {"city": "上海"}, "tags": ["vip", "老客户"],
             "note": "老客户续费意向强"},
            {"id": "b", "name": "李四", "amount": 80, "status": "潜在",
             "addr": {"city": "北京"}, "tags": ["新客户"], "note": "待跟进"},
            {"id": "c", "name": "Alice", "amount": 200, "status": "已成交",
             "note": "customer management system"},
            {"id": "d", "name": "王五", "status": "潜在"},
        ]
        for d in docs:
            status, _ = req("PUT", f"{proj}/{d['id']}", d, token)
            assert status == 200, status

        def query(body):
            status, r = req("POST", f"{proj}/query", body, token)
            assert status == 200, (status, r)
            return [d["id"] for d in r["documents"]], r["count"]

        def search(q):
            status, r = req("POST", f"{proj}/search", {"q": q}, token)
            assert status == 200, (status, r)
            return [d["id"] for d in r["documents"]], r["count"]

        check("eq", query({"where": [{"field": "status", "op": "eq", "value": "已成交"}]})[0] == ["a", "c"])
        check("ne incl missing", query({"where": [{"field": "addr.city", "op": "ne", "value": "上海"}]})[0] == ["b", "c", "d"])
        check("gt", query({"where": [{"field": "amount", "op": "gt", "value": 150}]})[0] == ["c"])
        check("gte", query({"where": [{"field": "amount", "op": "gte", "value": 150}]})[0] == ["a", "c"])
        check("lt", query({"where": [{"field": "amount", "op": "lt", "value": 100}]})[0] == ["b"])
        check("lte", query({"where": [{"field": "amount", "op": "lte", "value": 80}]})[0] == ["b"])
        check("nested eq", query({"where": [{"field": "addr.city", "op": "eq", "value": "上海"}]})[0] == ["a"])
        check("contains substring", query({"where": [{"field": "note", "op": "contains", "value": "续费"}]})[0] == ["a"])
        check("contains array", query({"where": [{"field": "tags", "op": "contains", "value": "vip"}]})[0] == ["a"])
        check("in", query({"where": [{"field": "status", "op": "in", "value": ["潜在"]}]})[0] == ["b", "d"])
        check("type guard", query({"where": [{"field": "amount", "op": "eq", "value": "150"}]})[1] == 0)
        ids, count = query({"orderBy": [{"field": "amount", "dir": "desc"}]})
        check("order desc missing last", ids == ["c", "a", "b", "d"] and count == 4, str(ids))
        ids, count = query({"orderBy": [{"field": "amount", "dir": "asc"}], "limit": 2, "offset": 1})
        check("paging+count", ids == ["a", "c"] and count == 4)

        # Injection attempts.
        status, _ = req("POST", f"{proj}/query",
                        {"where": [{"field": 'name" OR 1=1 --', "op": "eq", "value": "x"}]}, token)
        check("field injection 400", status == 400, str(status))
        ids, count = query({"where": [{"field": "name", "op": "eq", "value": "' OR '1'='1"}]})
        check("value injection bound", count == 0)
        status, _ = req("POST", f"{proj}/query",
                        {"where": [{"field": "name", "op": "like", "value": "x"}]}, token)
        check("unknown op 400", status == 400)
        status, _ = req("POST", f"{proj}/query", {"limit": 0}, token)
        check("bad limit 400", status == 400)
        status, _ = req("POST", f"{proj}/query", {})
        check("no token 401", status == 401)

        # FTS.
        check("fts chinese trigram", search("老客户")[0] == ["a"])
        check("fts partial latin", search("custom")[0] == ["c"])
        check("fts multi-term AND", search("customer management")[0] == ["c"])
        check("fts 2-char fallback", sorted(search("成交")[0]) == ["a", "c"])
        check("fts syntax literal", search('" OR "')[1] == 0)

        # Index sync on update + delete.
        d = dict(docs[0], note="全新备注内容", tags=["vip"])
        req("PUT", f"{proj}/a", d, token)
        check("fts update old gone", search("老客户")[1] == 0)
        check("fts update new found", search("全新备注")[0] == ["a"])
        req("DELETE", f"{proj}/a", token=token)
        check("fts delete gone", search("全新备注")[1] == 0)

        # Reserved ids still reachable via GET/PUT/DELETE?
        status, _ = req("PUT", f"{proj}/query", {"id": "query", "name": "保留字"}, token)
        status_get, _ = req("GET", f"{proj}/query", token=token)
        print(f"INFO doc id=query PUT={status} GET={status_get}")
        if status == 200:
            req("DELETE", f"{proj}/query", token=token)
    finally:
        proc.terminate()
        proc.wait(timeout=10)

    # Legacy backfill: DB with documents but no FTS table.
    legacy_dir = tempfile.mkdtemp(prefix="jm-legacy-")
    os.makedirs(os.path.join(legacy_dir, "projects"))
    conn = sqlite3.connect(os.path.join(legacy_dir, "projects", "old.db"))
    conn.execute("""CREATE TABLE documents (collection TEXT NOT NULL, id TEXT NOT NULL,
                    doc TEXT NOT NULL, updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (collection, id))""")
    conn.execute("INSERT INTO documents VALUES ('notes','n1',?,1)",
                 (json.dumps({"id": "n1", "text": "存量文档全文检索"}),))
    conn.commit()
    conn.close()
    proc = start_daemon(legacy_dir)
    try:
        token = open(os.path.join(legacy_dir, "master-token")).read().strip()
        status, r = req("POST", "/api/projects/old/collections/notes/search",
                        {"q": "存量文档"}, token)
        check("legacy backfill search", status == 200 and r["count"] == 1, str((status, r)))
    finally:
        proc.terminate()
        proc.wait(timeout=10)

    # Perf probe: 10k docs.
    perf_dir = tempfile.mkdtemp(prefix="jm-perf-")
    os.makedirs(os.path.join(perf_dir, "projects"))
    conn = sqlite3.connect(os.path.join(perf_dir, "projects", "big.db"))
    conn.execute("""CREATE TABLE documents (collection TEXT NOT NULL, id TEXT NOT NULL,
                    doc TEXT NOT NULL, updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (collection, id))""")
    rows = []
    for i in range(10000):
        rows.append(("items", f"i{i}", json.dumps({
            "id": f"i{i}", "name": f"客户{i}", "amount": i % 1000,
            "status": "已成交" if i % 3 == 0 else "潜在",
            "addr": {"city": "上海" if i % 5 == 0 else "北京"},
            "note": f"这是第{i}条客户跟进记录 management",
        }, ensure_ascii=False), i))
    conn.executemany("INSERT INTO documents VALUES (?,?,?,?)", rows)
    conn.commit()
    conn.close()
    t0 = time.time()
    proc = start_daemon(perf_dir)
    try:
        token = open(os.path.join(perf_dir, "master-token")).read().strip()
        # First touch triggers backfill of 10k docs.
        t1 = time.time()
        status, r = req("POST", "/api/projects/big/collections/items/query",
                        {"where": [{"field": "addr.city", "op": "eq", "value": "上海"},
                                   {"field": "amount", "op": "gte", "value": 900}],
                         "orderBy": [{"field": "amount", "dir": "desc"}], "limit": 20}, token)
        t2 = time.time()
        check("perf query ok", status == 200 and r["count"] > 0, f"count={r.get('count')}")
        print(f"PERF first-touch incl backfill 10k: {t2 - t1:.3f}s")
        for label, path, body in [
            ("field query", "/api/projects/big/collections/items/query",
             {"where": [{"field": "status", "op": "eq", "value": "已成交"},
                        {"field": "amount", "op": "gte", "value": 500}],
              "orderBy": [{"field": "amount", "dir": "desc"}], "limit": 20}),
            ("fts search", "/api/projects/big/collections/items/search",
             {"q": "客户跟进记录", "limit": 20}),
            ("fts latin", "/api/projects/big/collections/items/search",
             {"q": "management", "limit": 20}),
            ("short-term scan", "/api/projects/big/collections/items/search",
             {"q": "跟进", "limit": 20}),
        ]:
            times = []
            for _ in range(5):
                t = time.time()
                status, r = req("POST", path, body, token)
                times.append(time.time() - t)
                assert status == 200, (status, r)
            print(f"PERF {label} 10k docs: min={min(times)*1000:.1f}ms "
                  f"avg={sum(times)/len(times)*1000:.1f}ms count={r['count']}")
    finally:
        proc.terminate()
        proc.wait(timeout=10)

    print("FAILURES:", failures if failures else "none")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
