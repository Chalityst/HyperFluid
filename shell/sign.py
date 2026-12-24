"""Align and sign an APK: python shell/sign.py <in.apk> <out.apk> [key.jks]

Stands in for Google's zipalign and apksigner: APK Signature Scheme v2 with
an RSA key (as build.py makes it). Needs only `openssl` on the PATH.
"""
import hashlib, pathlib, struct, subprocess, sys, tempfile, zipfile


def openssl(*args, data=None):
    r = subprocess.run(["openssl", *map(str, args)], input=data, capture_output=True)
    if r.returncode:
        sys.exit("openssl failed: " + r.stderr.decode(errors="replace"))
    return r.stdout


def lp(b):
    return struct.pack("<I", len(b)) + b


def aligned(src, dst):
    """Files that aren't compressed start at a multiple of 4."""
    with zipfile.ZipFile(src) as a, zipfile.ZipFile(dst, "w") as b:
        for i in a.infolist():
            data = a.read(i)
            n = zipfile.ZipInfo(i.filename, (1981, 1, 1, 1, 1, 2))
            n.compress_type = i.compress_type
            if i.compress_type == zipfile.ZIP_STORED:
                at = b.fp.tell() + 30 + len(i.filename.encode())
                n.extra = bytes(-at % 4)
            b.writestr(n, data)


def sign(src, dst, key):
    with tempfile.TemporaryDirectory() as t:
        t = pathlib.Path(t)
        aligned(src, t / "a.apk")
        apk = (t / "a.apk").read_bytes()
        pem = openssl("pkcs12", "-in", key, "-passin", "pass:hyperfluid", "-nodes")
        (t / "key.pem").write_bytes(pem)
        cert = openssl("x509", "-in", t / "key.pem", "-outform", "DER")
        public = openssl("pkey", "-in", t / "key.pem", "-pubout", "-outform", "DER")
        end = apk.rindex(b"PK\x05\x06")
        size, at = struct.unpack("<II", apk[end + 12:end + 20])
        parts = [apk[:at], apk[at:at + size], apk[end:]]
        chunks = [p[i:i + (1 << 20)] for p in parts for i in range(0, len(p), 1 << 20)]
        sums = b"".join(hashlib.sha256(b"\xa5" + struct.pack("<I", len(c)) + c).digest() for c in chunks)
        digest = hashlib.sha256(b"\x5a" + struct.pack("<I", len(chunks)) + sums).digest()
        algorithm = struct.pack("<I", 0x0103)  # RSA PKCS#1 v1.5 with SHA-256
        signed = lp(lp(algorithm + lp(digest))) + lp(lp(cert)) + lp(b"")
        signature = openssl("dgst", "-sha256", "-sign", t / "key.pem", data=signed)
    signer = lp(signed) + lp(lp(algorithm + lp(signature))) + lp(public)
    value = struct.pack("<I", 0x7109871A) + lp(lp(signer))
    pairs = struct.pack("<Q", len(value)) + value
    n = struct.pack("<Q", len(pairs) + 24)
    block = n + pairs + n + b"APK Sig Block 42"
    tail = parts[2][:16] + struct.pack("<I", at + len(block)) + parts[2][20:]
    pathlib.Path(dst).write_bytes(parts[0] + block + parts[1] + tail)


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    key = sys.argv[3] if len(sys.argv) > 3 else pathlib.Path(__file__).resolve().parent / "build" / "key.jks"
    sign(sys.argv[1], sys.argv[2], key)
    print(f"{sys.argv[2]} ({pathlib.Path(sys.argv[2]).stat().st_size // 1024} KB)")
