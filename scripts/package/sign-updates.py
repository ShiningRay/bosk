#!/usr/bin/env python3
"""Sign Bosk portable update artifacts with Ed25519 and update version.json.

Pure Python standard library + the system `openssl` CLI (OpenSSL 3.x `pkeyutl -rawin`,
which produces standard pure Ed25519 detached signatures over the artifact bytes).
These raw Ed25519 signatures are verified by `crates/updater` using ring, and can also
be produced/verified by `minisign -E` (.minisig) for users who prefer minisign.

Key hygiene:
  - The Ed25519 private key is NEVER written into the repo, version.json, .sig files,
    or stdout/stderr. Pass it via `--key /secure/path/ed25519-private.pem` or env
    `BOSK_UPDATE_SIGNING_KEY` (a file path outside the repository).
  - Only the derived PUBLIC key (base64 of raw 32-byte Ed25519 public key) is printed,
    suitable for `update.public_key` settings or `--public-key`.

Usage examples:
  # Sign artifacts and write *.sig sidecars plus inline `signature` (base64) into version.json:
  python scripts/package/sign-updates.py \
      --key /secure/bosk-update-ed25519.pem \
      --version-json dist/version.json \
      --artifacts dist/bosk-0.2.0-windows-x86_64.zip \
      --write-sidecars --update-manifest --require-all

  # Verify an existing signature against a public key (base64 raw 32-byte key):
  python scripts/package/sign-updates.py \
      --verify-artifact dist/bosk-0.2.0-windows-x86_64.zip \
      --sig-file dist/bosk-0.2.0-windows-x86_64.zip.sig \
      --pubkey-base64 <base64-public-key>
"""

import argparse
import base64
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def run_checked(argv, input_bytes=None):
    proc = subprocess.run(argv, input=input_bytes, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError("command failed (%d): %s\n%s" % (proc.returncode, argv[0], err))
    return proc.stdout


def require_openssl():
    try:
        out = run_checked(["openssl", "version"])
    except (OSError, RuntimeError) as exc:
        raise SystemExit("openssl (OpenSSL 3.x) is required: %s" % exc)
    sys.stderr.write("[sign-updates] %s\n" % out.decode("utf-8", errors="replace").strip())


def public_key_der_from_private(key_path):
    der = run_checked([
        "openssl", "pkey", "-in", str(key_path), "-pubout", "-outform", "DER",
    ])
    # SubjectPublicKeyInfo for Ed25519 is 12-byte prefix + 32-byte raw public key.
    if len(der) != 44:
        raise SystemExit("expected Ed25519 SubjectPublicKeyInfo DER (44 bytes), got %d" % len(der))
    return der[12:]


def public_key_der_from_base64(b64_text):
    raw = base64.b64decode(b64_text.strip(), validate=True)
    if len(raw) != 32:
        raise SystemExit("public key must decode to 32 bytes, got %d" % len(raw))
    prefix = bytes.fromhex("302a300506032b6570032100")
    return prefix + raw


def write_temp_bytes(data, suffix):
    fd, path = tempfile.mkstemp(prefix="bosk-sign-", suffix=suffix)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
    except Exception:
        os.unlink(path)
        raise
    return path


def sign_file(key_path, artifact_path):
    raw_sig = run_checked([
        "openssl", "pkeyutl", "-sign", "-rawin",
        "-inkey", str(key_path),
        "-in", str(artifact_path),
    ])
    if len(raw_sig) != 64:
        raise RuntimeError("openssl produced %d-byte signature, expected 64" % len(raw_sig))
    return raw_sig


def verify_detached(pub_der, artifact_path, raw_sig):
    pub_pem = run_checked([
        "openssl", "pkey", "-pubin", "-inform", "DER", "-outform", "PEM",
    ], input_bytes=pub_der)
    pub_tmp = write_temp_bytes(pub_pem, ".pub.pem")
    sig_tmp = write_temp_bytes(raw_sig, ".sig")
    try:
        proc = subprocess.run([
            "openssl", "pkeyutl", "-verify", "-rawin",
            "-pubin", "-inkey", pub_tmp,
            "-in", str(artifact_path),
            "-sigfile", sig_tmp,
        ], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        return proc.returncode == 0
    finally:
        for p in (pub_tmp, sig_tmp):
            try:
                os.unlink(p)
            except OSError:
                pass


def main(argv=None):
    parser = argparse.ArgumentParser(description="Sign Bosk update artifacts (Ed25519 via openssl).")
    parser.add_argument("--key", default=os.environ.get("BOSK_UPDATE_SIGNING_KEY", ""),
                        help="Path to Ed25519 PEM private key (outside repo), or env BOSK_UPDATE_SIGNING_KEY")
    parser.add_argument("--artifacts", nargs="*", default=[],
                        help="Artifact files to sign")
    parser.add_argument("--version-json", default="",
                        help="Path to dist/version.json whose matching artifacts get `signature`")
    parser.add_argument("--write-sidecars", action="store_true",
                        help="Write <artifact>.sig sidecar files (base64 single line, LF)")
    parser.add_argument("--update-manifest", action="store_true",
                        help="Add base64 `signature` to matching artifacts in --version-json and write atomically")
    parser.add_argument("--require-all", action="store_true",
                        help="Fail if any entry in --version-json artifacts was not signed")
    parser.add_argument("--verify-artifact", default="", help="Verify mode: artifact path")
    parser.add_argument("--sig-file", default="", help="Verify mode: .sig file (base64 text) or raw 64-byte file")
    parser.add_argument("--pubkey-base64", default="", help="Verify mode: base64 of 32-byte raw Ed25519 public key")
    args = parser.parse_args(argv)

    if args.verify_artifact:
        if not args.sig_file or not args.pubkey_base64:
            raise SystemExit("--verify-artifact requires --sig-file and --pubkey-base64")
        pub_der = public_key_der_from_base64(args.pubkey_base64)
        sig_raw_bytes = Path(args.sig_file).read_bytes()
        if len(sig_raw_bytes) == 64:
            raw_sig = sig_raw_bytes
        else:
            raw_sig = base64.b64decode(sig_raw_bytes.decode("ascii").strip(), validate=True)
        ok = verify_detached(pub_der, args.verify_artifact, raw_sig)
        print(json.dumps({"verified": ok, "artifact": str(args.verify_artifact)}))
        return 0 if ok else 1

    if not args.key:
        raise SystemExit("--key or env BOSK_UPDATE_SIGNING_KEY is required")
    if not Path(args.key).is_file():
        raise SystemExit("private key PEM not found at given path (refusing to read non-file)")

    require_openssl()
    pub_raw = public_key_der_from_private(Path(args.key))
    pub_b64 = base64.b64encode(pub_raw).decode("ascii")
    pub_der = public_key_der_from_base64(pub_b64)

    targets = [Path(p) for p in args.artifacts]
    manifest_path = Path(args.version_json) if args.version_json else None
    manifest_data = None
    if manifest_path is not None:
        manifest_data = json.loads(manifest_path.read_text(encoding="utf-8"))

    signed_results = {}
    for artifact in targets:
        if not artifact.is_file():
            raise SystemExit("artifact not found: %s" % artifact)
        raw_sig = sign_file(Path(args.key), artifact)
        if not verify_detached(pub_der, artifact, raw_sig):
            raise SystemExit("self-verification failed for %s; refusing to emit signature" % artifact)
        sig_b64 = base64.b64encode(raw_sig).decode("ascii")
        sidecar_path = None
        if args.write_sidecars:
            sidecar_path = Path(str(artifact) + ".sig")
            sidecar_path.write_bytes((sig_b64 + "\n").encode("ascii"))
        signed_results[artifact.name] = {
            "sha256": hashlib_sha256(artifact),
            "bytes": artifact.stat().st_size,
            "signature": sig_b64,
            "sidecar": str(sidecar_path) if sidecar_path else None,
        }
        print("[sign-updates] signed %s (%d bytes), signature self-verified" % (artifact.name, artifact.stat().st_size))

    if manifest_data is not None and args.update_manifest:
        artifacts = manifest_data.get("artifacts")
        if not isinstance(artifacts, list):
            raise SystemExit("version.json has no `artifacts` array")
        matched = 0
        for entry in artifacts:
            if not isinstance(entry, dict):
                continue
            name = entry.get("name")
            if name in signed_results:
                entry["signature"] = signed_results[name]["signature"]
                # Also align size and sha256 with the actual signed bytes.
                entry["sha256"] = signed_results[name]["sha256"]
                entry["bytes"] = signed_results[name]["bytes"]
                matched += 1
        if args.require_all and matched != len(artifacts):
            raise SystemExit(
                "only %d of %d manifest artifacts were signed (--require-all set); manifest NOT modified"
                % (matched, len(artifacts))
            )
        tmp_path = Path(str(manifest_path) + ".tmp-sign")
        tmp_path.write_text(json.dumps(manifest_data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        os.replace(str(tmp_path), str(manifest_path))
        print("[sign-updates] updated %s (%d artifacts got `signature`)" % (manifest_path, matched))

    print("UPDATE_PUBLIC_KEY_BASE64=" + pub_b64)
    return 0


def hashlib_sha256(path):
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


if __name__ == "__main__":
    sys.exit(main())
