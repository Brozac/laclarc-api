#!/usr/bin/env python3
"""Apply the Serene v2 email palette to the transitional production bundle.

Issue #2: the three email templates compiled into the wasm (replacement /
shipped / tracking) still carry the old PDC purple palette. The Rust source
lives on the owner's PC (issue #1), so until src/ lands, the palette is
applied here — in CI, deterministically — as EQUAL-LENGTH byte replacements
inside the wasm's data section: every token is replaced by a token of the
exact same byte length, so offsets, section sizes, imports, exports and the
module structure are untouched. Only 20 color characters change; webhook /
Stripe / CJ logic lives elsewhere and is not affected.

Safety rails:
  * every replacement is byte-length-equal to what it replaces
  * the wasm must hash to PRE before patching and POST after (fail otherwise)
  * the patched wasm is re-validated with WebAssembly.validate() (via node)
  * index.js must contain zero palette tokens (fail if not — conscious handling)
  * idempotent: an already-patched bundle is a no-op fixed point (exit 0)

Retirement: once src/ lands and builds templates that already use the Serene
palette, delete this script and its workflow step (the source path skips them
automatically). If a NEW production build is consciously accepted with
`fetch_bundle.py --rewrite-pins`, update PRE/POST below or retire the patch —
the script refuses to run against unknown bundle hashes on purpose.

Usage:
  python3 scripts/patch_colors.py [worker_dir]   # CI / normal
  python3 scripts/patch_colors.py --derive-post  # LOCAL ONLY: patch + print POST sha
"""
import glob
import hashlib
import os
import re
import subprocess
import sys

WORKER_DEFAULT = "worker"

# BEGIN PATCH STATE — tied to the production bundle pinned in fetch_bundle.py
# (index.js b50ef929…, wasm b06c2708…). Do not change casually.
PRE_WASM_SHA = "b06c2708d985b8c927603913fc87111e645f493d5183d2afdc8e68a71e6e9dbc"
POST_WASM_SHA = "fad037fbe036939d9a0c25e4231da9de6ba2dd7687de9b88205896d623f92e8c"
# Old PDC token -> Serene v2 token. Same length, uppercase (the compiled
# templates store them uppercase; the lowercase variant is handled defensively).
REPLACEMENTS = [
    (b"#8B78C6", b"#5B7EA6"),  # headings <h2>            (--serene-primary)
    (b"#F9F8FC", b"#F4F8FB"),  # info box background      (--serene-bg)
    (b"#E5E7EB", b"#E2EBF3"),  # info box border          (--serene-line)
    (b"#1D1E3C", b"#2E4057"),  # tracking number text     (--serene-ink)
]
EXPECTED_TOTAL = 20  # 6 headings + 5 backgrounds + 5 borders + 4 spans
# END PATCH STATE

VALIDATE_JS = (
    "const fs=require('fs');const b=fs.readFileSync(process.argv[1]);"
    "if(!WebAssembly.validate(b)){console.error('WebAssembly.validate FAILED');process.exit(1);}"
    "console.log('WebAssembly.validate OK ('+b.length+' B)');"
)


def fail(msg):
    print(f"ERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def count_tokens(data):
    return sum(len(re.findall(re.escape(old), data, re.I)) for old, _ in REPLACEMENTS)


def patch_bytes(data):
    out = data
    for old, new in REPLACEMENTS:
        if len(old) != len(new):
            fail(f"internal: replacement not byte-length-equal: {old!r} -> {new!r}")
        out = out.replace(old, new).replace(old.lower(), new)
    return out


def main():
    derive = "--derive-post" in sys.argv[1:]
    args = [a for a in sys.argv[1:] if a != "--derive-post"]
    worker = args[0] if args else WORKER_DEFAULT

    wasm_paths = sorted(glob.glob(os.path.join(worker, "*.wasm")))
    if len(wasm_paths) != 1:
        fail(f"expected exactly one *.wasm under {worker}/, found: {wasm_paths or 'none'}")
    wasm_path = wasm_paths[0]
    wasm = open(wasm_path, "rb").read()
    sha = sha256(wasm)

    js_path = os.path.join(worker, "index.js")
    js = open(js_path, "rb").read() if os.path.exists(js_path) else b""

    total = count_tokens(wasm) + count_tokens(js)

    if total == 0:
        if derive:
            print(f"derive-post: bundle has no palette tokens (sha {sha}) — nothing to do")
            return
        if sha == POST_WASM_SHA and POST_WASM_SHA:
            print("patch_colors: bundle already carries the Serene palette (fixed point) — no-op")
            return
        fail(
            f"no palette tokens found but wasm sha {sha} is neither the patched POST "
            f"{POST_WASM_SHA or '(unset)'} — unexpected bundle state; investigate before deploying"
        )

    if sha != PRE_WASM_SHA:
        fail(
            f"wasm sha {sha} != PRE {PRE_WASM_SHA} — production moved; re-check pins "
            "consciously (fetch_bundle.py --rewrite-pins locally) before patching"
        )
    if count_tokens(js):
        fail(
            "index.js unexpectedly contains palette tokens — the entry is pinned and must "
            "not be auto-patched; investigate consciously"
        )

    patched = patch_bytes(wasm)
    if len(patched) != len(wasm):
        fail(f"length changed after patch: {len(wasm)} -> {len(patched)} — aborting")

    remaining = count_tokens(patched) + count_tokens(js)
    if remaining:
        fail(f"{remaining} old palette tokens still present after patch — aborting")

    post = sha256(patched)
    if not derive:
        if POST_WASM_SHA and post != POST_WASM_SHA:
            fail(f"patched wasm sha {post} != POST {POST_WASM_SHA} — aborting")
    elif not POST_WASM_SHA:
        print(f"derive-post: POST sha = {post}")

    open(wasm_path, "wb").write(patched)

    for old, new in REPLACEMENTS:
        n = len(re.findall(re.escape(old), wasm, re.I))
        print(f"  {old.decode()} -> {new.decode()}: {n} replaced")
    print(f"  total: {EXPECTED_TOTAL} expected, {sum(len(re.findall(re.escape(o), wasm, re.I)) for o, _ in REPLACEMENTS)} replaced")

    try:
        subprocess.run(["node", "-e", VALIDATE_JS, wasm_path], check=True)
    except FileNotFoundError:
        fail("node not found — cannot WebAssembly-validate the patched wasm; aborting")
    except subprocess.CalledProcessError:
        fail("WebAssembly.validate rejected the patched wasm — aborting")

    print(f"wasm: {sha[:12]}… -> {post[:12]}… ({len(patched)} bytes, length unchanged)")
    print(f"patch_colors: OK — Serene palette applied to {os.path.basename(wasm_path)}")


if __name__ == "__main__":
    main()
