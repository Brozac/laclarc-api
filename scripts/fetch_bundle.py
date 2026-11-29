#!/usr/bin/env python3
"""Pull the current laclarc-api compiled bundle from the live production worker.

Transitional helper: until the Rust source (src/) lands in this repo, the compiled
modules (entry JS + wasm + sourcemap) are sourced from the live production bundle
at deploy time, pinned by sha256 so a deploy can never silently revert a newer
production build.

Env: CF_API_TOKEN (required), CF_ACCOUNT_ID (optional override).
Writes: worker/index.js, worker/<wasm>, worker/index.js.map (when present).
"""
import hashlib
import os
import re
import sys
import urllib.request

WORKER = "laclarc-api"
ACCOUNT = os.environ.get("CF_ACCOUNT_ID", "7867230ae4d4bd94c4b38de6326d9dfd")

# sha256 pins — the deploy aborts if production modules drift from these hashes.
PINS = {
    "index.js": "46c63b418fd16d0ef7ba36566307a31eeaa3303b430ea49b069cd4f71f7249f3",
    "69ed6cff021704142ea6e24ed77ed87d552e6e81-index_bg.wasm":
        "b06c2708d985b8c927603913fc87111e645f493d5183d2afdc8e68a71e6e9dbc",
}
# auxiliary modules carried through without a pin
OPTIONAL = ("index.js.map",)


def fail(msg):
    print(f"ERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def main():
    token = os.environ.get("CF_API_TOKEN", "")
    if not token:
        fail("CF_API_TOKEN env var is required")
    url = f"https://api.cloudflare.com/client/v4/accounts/{ACCOUNT}/workers/scripts/{WORKER}"
    req = urllib.request.Request(url)
    req.add_header("Authorization", f"Bearer {token}")
    try:
        body = urllib.request.urlopen(req, timeout=60).read()
    except urllib.error.HTTPError as e:
        fail(f"fetch bundle failed: HTTP {e.code}")
    boundary = body[: body.find(b"\n")].rstrip(b"\r")
    if not boundary.startswith(b"--"):
        fail("unexpected response (not multipart) — check token permissions")
    os.makedirs("worker", exist_ok=True)
    found = set()
    for p in body.split(boundary)[1:]:
        if p.startswith(b"--"):
            break
        q = p.lstrip(b"\r\n")
        i = q.find(b"\r\n\r\n")
        sep = 4
        if i < 0:
            i = q.find(b"\n\n")
            sep = 2
        headers = q[:i].decode("utf-8", "replace")
        content = q[i + sep:]
        if content.endswith(b"\r\n"):
            content = content[:-2]
        m = re.search(r'name="([^"]+)"', headers)
        if not m:
            continue
        base = m.group(1).rsplit("/", 1)[-1]
        if base not in PINS and base not in OPTIONAL:
            continue
        sha = hashlib.sha256(content).hexdigest()
        if base in PINS and sha != PINS[base]:
            fail(
                f"production {base} sha256 changed ({sha[:16]}... != pin). "
                "A newer build exists outside this repo — do NOT revert it. "
                "Push the matching source (src/) or update the pin consciously."
            )
        with open(os.path.join("worker", base), "wb") as f:
            f.write(content)
        suffix = " (pin OK)" if base in PINS else " (no pin)"
        print(f"{base}: {len(content)} bytes, sha256 {sha[:16]}...{suffix}")
        found.add(base)
    missing = [n for n in PINS if n not in found]
    if missing:
        fail(f"pinned modules missing from production bundle: {', '.join(missing)}")
    print("bundle materialized OK")


if __name__ == "__main__":
    main()
