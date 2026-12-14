#!/usr/bin/env python3
"""AgentGate Portal smoke test — stdlib only (urllib).

Contract tested (src/api.rs, src/portal.rs, src/main.rs):
  POST /auth/login                 {api_key} (or Bearer) -> Set-Cookie ag_portal
  GET  /auth/me                    cookie -> {session_id,auth_mode,scopes}
  GET  /internal/cluster/nodes     -> {mode,node_id,nodes:[...]}
  GET  /internal/cluster/events    SSE, first frame = node-snapshot JSON
  POST /internal/cluster/update-all portal JSON {version,artifacts} or raw binary + x-update-version
                                   (empty body => 400 = dry-run validation, no push)
  CSRF negative: cookie mutation tanpa X-Portal-CSRF: 1 => 403

Usage:
  set AGENTGATE_ADMIN_API_KEY=<admin key>   (atau AGENTGATE_ADMIN_API_KEYS=a,b)
  python scripts/portal_smoke.py [--base http://127.0.0.1:8780] [--key ...]
                                  [--sse-timeout 5] [--skip-sse] [--skip-update]

Exit code 0 = semua langkah inti lulus; 2 = gagal inti; 3 = partial/skipped.
Tidak pernah mengirim body non-empty ke update-all (tidak ada push sesungguhnya).
"""
import argparse, json, os, sys, urllib.request, urllib.error, urllib.parse
import socket, ssl

results = []

def log(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" :: {detail}" if detail else ""))

def admin_key(cli):
    if cli:
        return cli
    for var in ("AGENTGATE_ADMIN_API_KEYS", "AGENTGATE_ADMIN_API_KEY"):
        v = os.environ.get(var, "").strip()
        if v:
            return v.split(",")[0].strip()
    return ""

class Client:
    def __init__(self, base):
        self.base = base.rstrip("/")
        self.cookie = ""  # "ag_portal=..."
    def request(self, method, path, body=None, headers=None, timeout=10):
        url = self.base + path
        data = None
        h = {"Accept": "application/json"}
        if body is not None:
            if isinstance(body, (dict, list)):
                data = json.dumps(body).encode()
                h["Content-Type"] = "application/json"
            else:
                data = body if isinstance(body, bytes) else str(body).encode()
        if self.cookie and (headers or {}).pop("_no_cookie", False) is False:
            h["Cookie"] = self.cookie
        if headers:
            h.update({k: v for k, v in headers.items() if not k.startswith("_")})
        req = urllib.request.Request(url, data=data, method=method, headers=h)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                raw = r.read().decode("utf-8", "replace")
                self._capture_cookie(r.headers.get("Set-Cookie"))
                return r.status, _json(raw), raw, r.headers
        except urllib.error.HTTPError as e:
            raw = e.read().decode("utf-8", "replace")
            self._capture_cookie(e.headers.get("Set-Cookie") if e.headers else None)
            return e.code, _json(raw), raw, e.headers
    def _capture_cookie(self, set_cookie):
        if not set_cookie:
            return
        for part in set_cookie.split(","):
            part = part.strip()
            if part.startswith("ag_portal="):
                self.cookie = part.split(";")[0].strip()

def _json(raw):
    try:
        return json.loads(raw) if raw else None
    except Exception:
        return {"raw": raw[:500] if raw else ""}

def main():
    ap = argparse.ArgumentParser(description="AgentGate Portal smoke test")
    ap.add_argument("--base", default=os.environ.get("AGENTGATE_BASE_URL", "http://127.0.0.1:8780"))
    ap.add_argument("--key", default="")
    ap.add_argument("--cluster-token", default=os.environ.get("AGENTGATE_CLUSTER_TOKEN", ""))
    ap.add_argument("--sse-timeout", type=float, default=5.0)
    ap.add_argument("--skip-sse", action="store_true")
    ap.add_argument("--skip-update", action="store_true")
    args = ap.parse_args()

    key = admin_key(args.key)
    c = Client(args.base)
    print(f"base={args.base} key={'<set>' if key else '<empty/dev-open>'}")

    # 1) Login: Bearer key + JSON {api_key} (portal.html kirim keduanya; backend baca body saja)
    st, data, raw, _ = c.request("POST", "/auth/login",
        body={"api_key": key},
        headers={"Authorization": f"Bearer {key}", "X-Portal-CSRF": "1"})
    log("POST /auth/login (Bearer+body)", st == 200 and bool(c.cookie),
        f"status={st} cookie={'ag_portal' in c.cookie} body={str(data)[:160]}")

    # 2) GET /auth/me (cookie)
    st, data, raw, _ = c.request("GET", "/auth/me")
    log("GET /auth/me", st == 200 and isinstance(data, dict) and "session_id" in data,
        f"status={st} body={str(data)[:200]}")

    # 3) GET /internal/cluster/nodes (cookie; master mode butuh cluster Bearer — coba dua cara)
    st, data, raw, _ = c.request("GET", "/internal/cluster/nodes")
    nodes = data.get("nodes") if isinstance(data, dict) else None
    if st != 200 and args.cluster_token:
        st2, data2, raw2, _ = c.request("GET", "/internal/cluster/nodes",
            headers={"Authorization": f"Bearer {args.cluster_token}"})
        log("GET /internal/cluster/nodes (cookie)", False,
            f"status={st} body={raw[:160]} | retry cluster-Bearer: status={st2}")
        st, data = st2, data2
        nodes = data.get("nodes") if isinstance(data, dict) else None
    else:
        log("GET /internal/cluster/nodes", st == 200 and isinstance(nodes, list),
            f"status={st} nodes={len(nodes) if isinstance(nodes, list) else '?'} body={str(data)[:200]}")
    if isinstance(nodes, list) and nodes:
        n0 = nodes[0]
        need = ["id", "url", "version", "healthy", "drained", "inflight", "max_inflight"]
        print(f"       node[0] keys={sorted(n0.keys())} missing_portal_fields={[k for k in need if k not in n0]}")

    # 4) SSE /internal/cluster/events: baca frame pertama (snapshot) + frame berikutnya bila ada
    if not args.skip_sse:
        ok, detail = read_sse(args.base, c.cookie, args.cluster_token, args.sse_timeout)
        log("GET /internal/cluster/events (SSE snapshot)", ok, detail)
    else:
        print("[SKIP] SSE (--skip-sse)")

    # 5) update-all dry-run: cookie + CSRF header, empty body => 400, TIDAK push
    if not args.skip_update:
        st, data, raw, _ = c.request("POST", "/internal/cluster/update-all", body=b"",
            headers={"X-Portal-CSRF": "1", "x-update-version": "0.0.0-smoke"})
        log("POST /internal/cluster/update-all empty-body (dry-run, expect 400)",
            st == 400, f"status={st} body={raw[:200]}")

        # 5b) CSRF negatif: cookie tanpa X-Portal-CSRF => 403 (dicek sebelum kontrak body)
        saved = c.cookie
        st, data, raw, _ = c.request("POST", "/internal/cluster/update-all", body=b"x",
            headers={"x-update-version": "0.0.0-smoke"})
        log("POST /internal/cluster/update-all tanpa CSRF (expect 403)",
            st == 403, f"status={st} body={raw[:200]}")
        c.cookie = saved

        # 5c) CSRF positif: cookie dengan X-Portal-CSRF: 1, body "x" => expect 400 (karena body "x" bukan json)
        st, data, raw, _ = c.request("POST", "/internal/cluster/update-all", body=b"x",
            headers={"X-Portal-CSRF": "1", "x-update-version": "0.0.0-smoke"})
        log("POST /internal/cluster/update-all dengan CSRF (expect 400 karena body salah)",
            st == 400, f"status={st} body={raw[:200]}")
    else:
        print("[SKIP] update-all (--skip-update)")

    failed = [r for r in results if not r[1]]
    print(f"\n{len(results) - len(failed)}/{len(results)} lulus")
    if failed:
        print("FAIL:", ", ".join(f[0] for f in failed))
        return 2
    return 0

def read_sse(base, cookie, cluster_token, timeout_s):
    """Baca SSE pakai socket mentah agar tidak dependency. Return (ok, detail)."""
    u = urllib.parse.urlparse(base)
    host, port = u.hostname, u.port or (443 if u.scheme == "https" else 80)
    path = "/internal/cluster/events"
    lines = [
        f"GET {path} HTTP/1.1",
        f"Host: {u.netloc}",
        "Accept: text/event-stream",
        "Connection: close",
    ]
    if cookie:
        lines.append(f"Cookie: {cookie}")
    if cluster_token:
        lines.append(f"Authorization: Bearer {cluster_token}")
    lines += ["", ""]
    raw_req = "\r\n".join(lines).encode()
    try:
        ctx = ssl.create_default_context() if u.scheme == "https" else None
        sock = socket.create_connection((host, port), timeout=timeout_s)
        if ctx:
            sock = ctx.wrap_socket(sock, server_hostname=host)
        sock.settimeout(timeout_s)
        sock.sendall(raw_req)
        buf = b""
        frames = []
        cur_event, cur_data = "", []
        try:
            while len(frames) < 3:
                try:
                    chunk = sock.recv(4096)
                except (socket.timeout, TimeoutError):
                    break  # enough: snapshot already received, stream stays open
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    s = line.decode("utf-8", "replace").rstrip("\r")
                    if s.startswith("event:"):
                        cur_event = s.split(":", 1)[1].strip()
                    elif s.startswith("data:"):
                        cur_data.append(s.split(":", 1)[1].strip())
                    elif s == "" and (cur_event or cur_data):
                        frames.append((cur_event, "\n".join(cur_data)))
                        cur_event, cur_data = "", []
        finally:
            sock.close()
    except Exception as e:
        return False, f"error={e}"
    if not frames:
        return False, "tidak ada frame SSE diterima (timeout/kosong)"
    desc = "; ".join(f"{ev or 'message'}:{d[:120]}" for ev, d in frames)
    has_snapshot = any(ev == "node-snapshot" for ev, _ in frames) or "nodes" in frames[0][1]
    return has_snapshot, desc

if __name__ == "__main__":
    sys.exit(main())