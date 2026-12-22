"""Build HyperFluid's Android shell: python shell/build.py [out.apk]

Needs a JDK on PATH and, in the folder HF_ANDROID_SDK names, Google's
Android 14 platform (android.jar) and build tools 34, unpacked anywhere in
it. No Gradle and no libraries: framework APIs only. The APK is signed with
a key made on first use (shell/build/key.jks, never committed).
"""
import os, pathlib, shutil, subprocess, sys, zipfile

here = pathlib.Path(__file__).resolve().parent
sdk = pathlib.Path(os.environ.get("HF_ANDROID_SDK") or sys.exit("set HF_ANDROID_SDK (see the top of this file)"))
out = here / "build"


def find(name):
    return str(next(sdk.rglob(name), None) or sys.exit(f"no {name} in {sdk}"))


def run(*cmd):
    r = subprocess.run([str(c) for c in cmd], capture_output=True, text=True)
    text = "\n".join(l for l in (r.stdout + r.stderr).splitlines() if not l.startswith(("WARNING:", "Note:")) and l.strip())
    if r.returncode:
        sys.exit(f"{pathlib.Path(str(cmd[0])).name} failed:\n{text}")
    if text:
        print(text)


apk = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else out / "HyperFluidShell.apk"
jar, d8 = find("android.jar"), find("d8.jar")
for d in ("classes", "gen", "dex"):
    shutil.rmtree(out / d, ignore_errors=True)
    (out / d).mkdir(parents=True)
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "compile", "--dir", here / "res", "-o", out / "res.zip")
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "link", "-I", jar, "--manifest", here / "AndroidManifest.xml", "--java", out / "gen", "-o", out / "base.apk", out / "res.zip", "--auto-add-overlay")
sources = [*(here / "src").rglob("*.java"), *(out / "gen").rglob("*.java")]
# (-parameters: new javacs name parameters halfway without it, which d8 34 crashes on.)
run("javac", "-encoding", "utf-8", "-source", "17", "-target", "17", "-XDstringConcat=inline", "-Xlint:-options", "-proc:none", "-parameters", "-classpath", jar, "-d", out / "classes", *sources)
run("java", "-cp", d8, "com.android.tools.r8.D8", "--release", "--min-api", "34", "--lib", jar, "--output", out / "dex", *(out / "classes").rglob("*.class"))
with zipfile.ZipFile(out / "base.apk", "a", zipfile.ZIP_DEFLATED) as z:
    z.write(out / "dex" / "classes.dex", "classes.dex")
run(find("zipalign.exe" if os.name == "nt" else "zipalign"), "-f", "4", out / "base.apk", out / "aligned.apk")
key = out / "key.jks"
if not key.exists():
    home = subprocess.run(["java", "-XshowSettings:properties", "-version"], capture_output=True, text=True).stderr
    home = next(l.split("=", 1)[1].strip() for l in home.splitlines() if "java.home" in l)
    run(pathlib.Path(home) / "bin" / "keytool", "-genkeypair", "-keystore", key, "-storepass", "hyperfluid", "-alias", "shell", "-keyalg", "RSA", "-keysize", "2048", "-validity", "10000", "-dname", "CN=HyperFluid Shell")
run("java", "-jar", find("apksigner.jar"), "sign", "--ks", key, "--ks-pass", "pass:hyperfluid", "--v1-signing-enabled", "false", "--out", apk, out / "aligned.apk")
print(f"{apk} ({apk.stat().st_size // 1024} KB)")
