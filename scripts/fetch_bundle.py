#!/usr/bin/env python3
"""Pull the current laclarc-api compiled bundle from the live production worker.

Transitional helper: until the Rust source (src/) lands in this repo, the compiled
modules (entry JS + wasm + sourcemap) are sourced from the live production bundle
at deploy time, pinned by sha256 so a deploy can never silently revert a newer
production build.

Env: CF_API_TOKEN (required), CF_ACCOUNT_ID (optional override).
Writes: worker/index.js, worker/<wasm>, worker/index.js.map (when present).

Usage:
  python3 scripts/fetch_bundle.py                 # CI / normal: verify pins, abort on drift
  python3 scripts/fetch_bundle.py --rewrite-pins  # LOCAL ONLY: accept current production
                                                  # as the new pins (rewrites this file)
"""
import hashlib
import os
import re
import sys
import urllib.error
import urllib.request

WORKER = "laclarc-api"
ACCOUNT = os.environ.get("CF_ACCOUNT_ID", "7867230ae4d4bd94c4b38de6326d9dfd")

# sha256 pins — the deploy aborts if production modules drift from these hashes.
# BEGIN PINS
PINS = {
    "69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-index_bg.wasm":
        "b06c2708d985b8c927603913fc87111e645f493d5183d2afdc8e68a71e6e9dbc",
    "index.js":
        "b50ef929cbe97d1198315ca365125739632a93befbb64a4a10509b22909f9f55",
}
# END PINS
# Post-patch pins (issue #2): the sha256 the wasm carries AFTER
# scripts/patch_colors.py applies the Serene email palette. Production may
# legitimately hold pre-patch bytes (fresh fetch target) or post-patch bytes
# (our own last deploy) — both accepted; anything else is drift and aborts.
# Update/retire together with patch_colors.py.
# BEGIN POST-PINS
POST_PINS = {
    "69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-69ed6cff021704142ea6e24ed77ed87d552e6e81-index_bg.wasm":
        "fad037fbe036939d9a0c25e4231da9de6ba2dd7687de9b88205896d623f92e8c",
}
# END POST-PINS
# auxiliary modules carried through without a pin
OPTIONAL = ("index.js.map",)


def fail(msg):
    print(f"ERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def fetch_modules(token):
    """Return {basename: bytes} for every module in the production bundle."""
    url = f"https://api.cloudflare.com/client/v4/accounts/{ACCOUNT}/workers/scripts/{WORKER}"
    req = urllib.request.Request(url)
    req.add_header("Authorization", f"Bearer {token}")
    try:
        body = urllib.request.urlopen(req, timeout=60).read()
    except urllib.error.HTTPError as e:
        fail(f"fetch bundle failed: HTTP {e.code}")
    except urllib.error.URLError as e:
        fail(f"fetch bundle failed: {e.reason}")
    boundary = body[: body.find(b"\n")].rstrip(b"\r")
    if not boundary.startswith(b"--"):
        fail("unexpected response (not multipart) — check token permissions")
    modules = {}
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
        modules[m.group(1).rsplit("/", 1)[-1]] = content
    return modules


def rewrite_pins(modules):
    """Rewrite the PINS block in this file from the live production modules."""
    if os.environ.get("CI") or os.environ.get("GITHUB_ACTIONS"):
        fail("--rewrite-pins is local-only; refusing to run in CI")
    pinned = {
        n: hashlib.sha256(c).hexdigest()
        for n, c in sorted(modules.items())
        if n == "index.js" or n.endswith(".wasm")
    }
    if "index.js" not in pinned or not any(n.endswith(".wasm") for n in pinned):
        fail(f"production bundle lacks index.js/.wasm (found: {sorted(modules)})")
    lines = ["PINS = {"]
    for n, h in pinned.items():
        if len(n) + len(h) > 60:
            lines.append(f'    "{n}":\n        "{h}",')
        else:
            lines.append(f'    "{n}": "{h}",')
    lines.append("}")
    block = "\n".join(lines)
    path = os.path.abspath(__file__)
    with open(path, encoding="utf-8") as f:
        src = f.read()
    new, n = re.subn(
        r"(# BEGIN PINS\n).*?(\n# END PINS)",
        lambda m: m.group(1) + block + m.group(2),
        src,
        flags=re.S,
    )
    if n != 1:
        fail("could not locate the BEGIN PINS / END PINS markers")
    with open(path, "w", encoding="utf-8") as f:
        f.write(new)
    for n_, h in pinned.items():
        print(f"pinned {n_}: {h}")
    print("PINS updated — review `git diff`, then commit and push.")


def main():
    token = os.environ.get("CF_API_TOKEN", "")
    if not token:
        fail("CF_API_TOKEN env var is required")
    modules = fetch_modules(token)

    if "--rewrite-pins" in sys.argv[1:]:
        rewrite_pins(modules)
        return

    drifted = []
    for name, expected in PINS.items():
        if name not in modules:
            continue
        sha = hashlib.sha256(modules[name]).hexdigest()
        if sha != expected and sha != POST_PINS.get(name, ""):
            drifted.append((name, sha, expected))
    if drifted:
        for name, sha, expected in drifted:
            print(f"DRIFT {name}\n  production: {sha}\n  pin:        {expected} (or post-patch {POST_PINS.get(name, 'n/a')})", file=sys.stderr)
        fail(
            "production modules changed vs pins (pre-patch or post-patch). A newer build "
            "exists outside this repo — do NOT revert it. Push the matching source (src/) "
            "or update the pins consciously (locally: CF_API_TOKEN=... python3 scripts/"
            "fetch_bundle.py --rewrite-pins), then update/retire patch_colors.py."
        )

    missing = [n for n in PINS if n not in modules]
    if missing:
        fail(
            f"pinned modules missing from production bundle: {', '.join(missing)} "
            f"(production has: {', '.join(sorted(modules))}). "
            "If the wasm filename changed, run --rewrite-pins locally."
        )

    os.makedirs("worker", exist_ok=True)
    for name, content in modules.items():
        if name not in PINS and name not in OPTIONAL:
            continue
        with open(os.path.join("worker", name), "wb") as f:
            f.write(content)
        sha = hashlib.sha256(content).hexdigest()
        suffix = " (pin OK)" if name in PINS else " (no pin)"
        print(f"{name}: {len(content)} bytes, sha256 {sha[:16]}...{suffix}")
    print("bundle materialized OK")


if __name__ == "__main__":
    main()
