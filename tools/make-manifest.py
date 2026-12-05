#!/usr/bin/env python3
"""Release manifest for the in-app updaters (see release.yml and App/UpdateCore.swift).

  make-manifest.py payload <version> <file>...      -> prints the payload JSON (the bytes that get signed)
  make-manifest.py wrap <payload.json> <sig.bin>     -> prints CloudSync-<version>-manifest.json

The payload lists name, size and SHA-256 of each release file. The signature is ed25519 over the exact payload
bytes (openssl pkeyutl -sign -rawin). The apps check it with the public key in tools/update-signing-public.pem.
"""
import base64, hashlib, json, os, sys

def payload(version, files):
    out = []
    for f in files:
        h = hashlib.sha256()
        with open(f, "rb") as fh:
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
        out.append({"name": os.path.basename(f), "size": os.path.getsize(f), "sha256": h.hexdigest()})
    doc = {"type": "cloudsync-release-manifest", "version": version, "files": out}
    sys.stdout.write(json.dumps(doc, separators=(",", ":")))

def wrap(payload_file, sig_file):
    p = open(payload_file, "rb").read()
    s = open(sig_file, "rb").read()
    if len(s) != 64:
        sys.exit("signature must be 64 bytes")
    json.loads(p)  # must be JSON
    doc = {"format": 1, "key": "release", "payload": base64.b64encode(p).decode(), "signature": base64.b64encode(s).decode()}
    sys.stdout.write(json.dumps(doc, indent=1) + "\n")

if __name__ == "__main__":
    if len(sys.argv) >= 4 and sys.argv[1] == "payload":
        payload(sys.argv[2], sys.argv[3:])
    elif len(sys.argv) == 4 and sys.argv[1] == "wrap":
        wrap(sys.argv[2], sys.argv[3])
    else:
        sys.exit(__doc__)
