#!/usr/bin/env python3
"""Daemon performance bench (night slice 26).

Release binary, temp data dir, rate limits disabled. Seeds
10k/100k documents directly into the project SQLite file (with
FTS rows, mirroring query.rs) so seeding time does not pollute
query numbers; everything measured goes through the HTTP API.

Usage:
  cargo build --release -p jm-daemon
  python3 scripts/bench_daemon.py --label baseline --out /tmp/bench-baseline.json
"""
import argparse
import base64
import http.client
import multiprocessing as mp
import json
import os
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target/release/jm-daemon")
PORT = 18799
HOST = "127.0.0.1"


class Client:
    def __init__(self, token):
        self.token = token
        self.conn = http.client.HTTPConnection(HOST, PORT, timeout=120)

    def req(self, method, path, body=None, raw=False):
        data = None
        headers = {"authorization": f"Bearer {self.token}"}
        if body is not None:
            data = body if isinstance(body, (bytes, str)) else json.dumps(body)
            if isinstance(data, str):
                data = data.encode()
            headers["content-type"] = "application/json"
        t0 = time.perf_counter()
        self.conn.request(method, path, data, headers)
        resp = self.conn.getresponse()
        payload = resp.read()
        dt = time.perf_counter() - t0
        if resp.status >= 400:
            raise RuntimeError(f"{method} {path} -> {resp.status} {payload[:200]}")
        return dt, payload if raw else (json.loads(payload) if payload else None)


def stats(name, times, extra=""):
    times = sorted(times)
    n = len(times)
    r = {
        "name": name, "n": n,
        "p50_ms": round(statistics.median(times) * 1000, 2),
        "p95_ms": round(times[min(n - 1, int(n * 0.95))] * 1000, 2),
        "mean_ms": round(statistics.mean(times) * 1000, 2),
        "rps": round(n / sum(times), 1) if sum(times) else 0,
    }
    print(f"{name:42s} n={n:<5d} p50={r['p50_ms']:>9}ms p95={r['p95_ms']:>9}ms "
          f"mean={r['mean_ms']:>9}ms {extra}")
    return r


def start_daemon(data_dir):
    env = dict(os.environ,
               JM_RATE_LIMIT_IP_PER_MIN="0",
               JM_RATE_LIMIT_PROJECT_PER_MIN="0",
               JM_RATE_LIMIT_CREDENTIAL_PER_MIN="0")
    proc = subprocess.Popen(
        [BIN, "--addr", f"{HOST}:{PORT}", "--data-dir", data_dir,
         "--apps-dir", os.path.join(ROOT, "apps")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    for _ in range(200):
        try:
            c = http.client.HTTPConnection(HOST, PORT, timeout=2)
            c.request("GET", "/health")
            if c.getresponse().status == 200:
                return proc
        except Exception:
            time.sleep(0.1)
    proc.kill()
    raise RuntimeError("daemon did not start")


def seed(data_dir, token):
    """Touch the project so the daemon creates schema, then bulk
    insert documents + FTS rows in one transaction."""
    c = Client(token)
    c.req("PUT", "/api/projects/bench/kv/warm", {"value": 1})
    db = os.path.join(data_dir, "projects", "bench.db")
    conn = sqlite3.connect(db, timeout=60)
    cities = ["上海", "北京", "深圳", "广州", "杭州"]
    for coll, count in (("items10k", 10_000), ("items100k", 100_000)):
        rows, fts = [], []
        for i in range(count):
            doc = {"id": f"d{i}", "name": f"客户{i}", "amount": i % 1000,
                   "status": "已成交" if i % 3 == 0 else "潜在",
                   "city": cities[i % 5],
                   "note": f"跟进记录 编号{i} 续费意向 customer note {i}"}
            rows.append((coll, f"d{i}", json.dumps(doc, ensure_ascii=False)))
        conn.executemany(
            "INSERT INTO documents (collection, id, doc) VALUES (?,?,?)", rows)
        cur = conn.execute(
            "SELECT rowid, id, doc FROM documents WHERE collection=?", (coll,))
        for rowid, did, raw in cur.fetchall():
            doc = json.loads(raw)
            text = " ".join(str(v) for v in doc.values() if isinstance(v, str))
            fts.append((rowid, coll, did, text))
        conn.executemany(
            "INSERT INTO documents_fts (rowid, collection, doc_id, text) "
            "VALUES (?,?,?,?)", fts)
        conn.commit()
        print(f"seeded {coll}: {count}")
    conn.close()


def concurrent(name, workers, per_worker, fn):
    times, errors = [], []
    lock = threading.Lock()

    def run(w):
        try:
            local = fn(w)
            with lock:
                times.extend(local)
        except Exception as e:  # noqa: BLE001
            with lock:
                errors.append(str(e))

    t0 = time.perf_counter()
    threads = [threading.Thread(target=run, args=(w,)) for w in range(workers)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    wall = time.perf_counter() - t0
    r = stats(name, times, f"wall={wall:.2f}s thr={len(times)/wall:.0f}/s err={len(errors)}")
    r["throughput"] = round(len(times) / wall, 1)
    r["errors"] = len(errors)
    if errors:
        print("  first error:", errors[0])
    return r


def mixed_worker(arg):
    token, base, offset = arg
    times, errors = [], []
    lock = threading.Lock()

    def run(w):
        cl = Client(token)
        out = []
        for i in range(60):
            kind = i % 4
            if kind == 0:
                out.append(cl.req("GET", f"{base}/kv/k{w % 100}")[0])
            elif kind == 1:
                out.append(cl.req("PUT", f"{base}/kv/m{w}", {"value": i})[0])
            elif kind == 2:
                out.append(cl.req(
                    "GET", f"{base}/collections/items10k/d{(w * 60 + i) % 10000}")[0])
            else:
                out.append(cl.req(
                    "POST", f"{base}/collections/items10k/query",
                    {"where": [{"field": "amount", "op": "gte", "value": 990}],
                     "limit": 20})[0])
        with lock:
            times.extend(out)

    threads = [threading.Thread(target=run, args=(offset + w,))
               for w in range(10)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return times


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--label", default="run")
    ap.add_argument("--out", default="")
    args = ap.parse_args()
    if not os.path.exists(BIN):
        sys.exit("build first: cargo build --release -p jm-daemon")
    # JM_BENCH_DIR overrides; default /tmp (tmpfs on the dev VM:
    # numbers are then CPU-bound, not disk-fsync-bound — say so
    # when reporting). The seeded DB is ~130MB.
    bench_root = os.environ.get("JM_BENCH_DIR") or None
    if bench_root:
        os.makedirs(bench_root, exist_ok=True)
    data_dir = tempfile.mkdtemp(prefix="jm-bench-", dir=bench_root)
    results = []
    proc = start_daemon(data_dir)
    try:
        token = open(os.path.join(data_dir, "master-token")).read().strip()
        seed(data_dir, token)
        c = Client(token)
        base = "/api/projects/bench"

        # --- collections list / query / FTS at 10k and 100k ---
        for coll in ("items10k", "items100k"):
            times = [c.req("GET", f"{base}/collections/{coll}")[0]
                     for _ in range(5 if coll == "items10k" else 3)]
            results.append(stats(f"list full {coll}", times))
            times, counts = [], []
            for _ in range(10):
                dt, r = c.req("GET", f"{base}/collections/{coll}?limit=100&offset=0")
                times.append(dt)
                counts.append(len(r["documents"]))
            results.append(stats(f"list limit=100 {coll}", times,
                                 f"returned={counts[0]}"))
            q = {"where": [{"field": "status", "op": "eq", "value": "已成交"},
                           {"field": "amount", "op": "gte", "value": 500}],
                 "orderBy": [{"field": "amount", "dir": "desc"}], "limit": 50}
            times = [c.req("POST", f"{base}/collections/{coll}/query", q)[0]
                     for _ in range(20)]
            results.append(stats(f"field query eq+gte+order {coll}", times))
            times = [c.req("POST", f"{base}/collections/{coll}/search",
                           {"q": "续费意向", "limit": 50})[0] for _ in range(20)]
            results.append(stats(f"FTS search common-term {coll}", times))
            times = [c.req("POST", f"{base}/collections/{coll}/search",
                           {"q": "编号9999", "limit": 50})[0] for _ in range(20)]
            results.append(stats(f"FTS search selective {coll}", times))

        # --- KV sequential + concurrent ---
        times = [c.req("PUT", f"{base}/kv/k{i % 100}", {"value": {"v": i}})[0]
                 for i in range(500)]
        results.append(stats("kv put sequential", times))
        times = [c.req("GET", f"{base}/kv/k{i % 100}")[0] for i in range(500)]
        results.append(stats("kv get sequential", times))

        def kv_mix(w):
            cl = Client(token)
            cl.req("PUT", f"{base}/kv/w{w}", {"value": 0})
            out = []
            for i in range(200):
                if i % 2:
                    out.append(cl.req("PUT", f"{base}/kv/w{w}", {"value": i})[0])
                else:
                    out.append(cl.req("GET", f"{base}/kv/w{w}")[0])
            return out
        results.append(concurrent("kv mix 10 clients x200", 10, 200, kv_mix))

        def doc_put(w):
            cl = Client(token)
            return [cl.req("PUT", f"{base}/collections/writes/w{w}-{i}",
                           {"id": f"w{w}-{i}", "name": "写入", "amount": i})[0]
                    for i in range(100)]
        results.append(concurrent("doc upsert 10 clients x100", 10, 100, doc_put))

        # --- large file up/download (4 MiB, base64 data URL) ---
        blob = os.urandom(4 * 1024 * 1024)
        payload = {"name": "blob.bin",
                   "data": "data:application/octet-stream;base64,"
                           + base64.b64encode(blob).decode()}
        times, fid = [], None
        for _ in range(5):
            dt, r = c.req("POST", f"{base}/files", payload)
            times.append(dt)
            fid = r["id"]
        results.append(stats("file upload 4MiB", times))
        times = [c.req("GET", f"{base}/files/{fid}", raw=True)[0]
                 for _ in range(10)]
        results.append(stats("file download 4MiB", times))

        # --- mixed load, 50 clients (5 processes x 10 threads;
        # one Python process would GIL-cap the client itself) ---
        t0 = time.perf_counter()
        with mp.Pool(5) as pool:
            chunks = pool.map(mixed_worker,
                              [(token, base, p * 10) for p in range(5)])
        wall = time.perf_counter() - t0
        times = [t for chunk in chunks for t in chunk]
        r = stats("mixed 50 clients x60", times,
                  f"wall={wall:.2f}s thr={len(times)/wall:.0f}/s")
        r["throughput"] = round(len(times) / wall, 1)
        results.append(r)

        # --- realtime: 100 subscribers, 20 events ---
        received = [0] * 100
        last_at = [0.0] * 100
        stop = threading.Event()

        def subscriber(idx):
            s = socket.create_connection((HOST, PORT), timeout=30)
            s.sendall((f"GET {base}/realtime HTTP/1.1\r\nHost: {HOST}\r\n"
                       f"Authorization: Bearer {token}\r\n"
                       "Accept: text/event-stream\r\n\r\n").encode())
            buf = b""
            s.settimeout(30)
            try:
                while not stop.is_set():
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    buf += chunk
                    n = buf.count(b"bench-event-")
                    if n > received[idx]:
                        received[idx] = n
                        last_at[idx] = time.perf_counter()
            except Exception:
                pass
            finally:
                s.close()

        subs = [threading.Thread(target=subscriber, args=(i,), daemon=True)
                for i in range(100)]
        for t in subs:
            t.start()
        time.sleep(1.5)  # all connected
        t0 = time.perf_counter()
        for i in range(20):
            c.req("PUT", f"{base}/kv/bench-event-{i}", {"value": i})
        deadline = time.time() + 15
        while time.time() < deadline and min(received) < 20:
            time.sleep(0.05)
        stop.set()
        complete = sum(1 for n in received if n >= 20)
        fanout = (max(last_at) - t0) * 1000 if complete else -1
        print(f"realtime 100 subs x20 events: complete={complete}/100 "
              f"all-received in {fanout:.0f}ms")
        results.append({"name": "realtime 100 subs x20", "complete": complete,
                        "fanout_ms": round(fanout, 1)})

        # --- function cold start (fresh daemon) + warm ---
        proc.terminate()
        proc.wait(timeout=10)
        proc = start_daemon(data_dir)
        c = Client(token)
        dt, _ = c.req("GET", "/api/projects/bitable/fn/stats")
        print(f"function cold first call: {dt*1000:.1f}ms")
        times = [c.req("GET", "/api/projects/bitable/fn/stats")[0]
                 for _ in range(30)]
        r = stats("function warm stats", times)
        r["cold_ms"] = round(dt * 1000, 2)
        results.append(r)
    finally:
        import shutil
        shutil.rmtree(data_dir, ignore_errors=True)
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
    out = {"label": args.label, "results": results}
    if args.out:
        with open(args.out, "w") as f:
            json.dump(out, f, ensure_ascii=False, indent=1)
        print("wrote", args.out)


if __name__ == "__main__":
    main()
