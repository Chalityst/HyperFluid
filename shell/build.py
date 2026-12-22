"""Build HyperFluid's Android shell: python shell/build.py [out.apk]

Needs a JDK on PATH and, in the folder HF_ANDROID_SDK names, Google's
Android 14 platform (android.jar) and build tools 34, unpacked anywhere in
it. No Gradle and no libraries: framework APIs only. The APK is signed with
a key made on first use (shell/build/key.jks, never committed).

Beside it goes HyperFluidDesktop.apk, a resource overlay for desktop mode
(shell/role). The Java files in shell/stubs declare parts of Android that
android.jar leaves out: code is compiled against them, and they aren't packed.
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
for d in ("classes", "gen", "dex", "stubs"):
    shutil.rmtree(out / d, ignore_errors=True)
    (out / d).mkdir(parents=True)
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "compile", "--dir", here / "res", "-o", out / "res.zip")
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "link", "-I", jar, "--manifest", here / "AndroidManifest.xml", "--java", out / "gen", "-o", out / "base.apk", out / "res.zip", "--auto-add-overlay")
run("javac", "-encoding", "utf-8", "-source", "17", "-target", "17", "-Xlint:-options", "-proc:none", "-classpath", jar, "-d", out / "stubs", *(here / "stubs").rglob("*.java"))
sources = [*(here / "src").rglob("*.java"), *(out / "gen").rglob("*.java")]
# (-parameters: d8 34 fails on the nameless parameters that JDK 21 and later write.)
run("javac", "-encoding", "utf-8", "-source", "17", "-target", "17", "-XDstringConcat=inline", "-parameters", "-Xlint:-options", "-proc:none", "-classpath", os.pathsep.join([str(out / "stubs"), jar]), "-d", out / "classes", *sources)
run("java", "-cp", d8, "com.android.tools.r8.D8", "--release", "--min-api", "34", "--lib", jar, "--classpath", out / "stubs", "--output", out / "dex", *(out / "classes").rglob("*.class"))
with zipfile.ZipFile(out / "base.apk", "a", zipfile.ZIP_DEFLATED) as z:
    z.write(out / "dex" / "classes.dex", "classes.dex")
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "compile", "--dir", here / "role" / "res", "-o", out / "role.zip")
run(find("aapt2.exe" if os.name == "nt" else "aapt2"), "link", "-I", jar, "--manifest", here / "role" / "AndroidManifest.xml", "-o", out / "role.apk", out / "role.zip")
key = out / "key.jks"
if not key.exists():
    home = subprocess.run(["java", "-XshowSettings:properties", "-version"], capture_output=True, text=True).stderr
    home = next(l.split("=", 1)[1].strip() for l in home.splitlines() if "java.home" in l)
    run(pathlib.Path(home) / "bin" / "keytool", "-genkeypair", "-keystore", key, "-storepass", "hyperfluid", "-alias", "shell", "-keyalg", "RSA", "-keysize", "2048", "-validity", "10000", "-dname", "CN=HyperFluid Shell")
for base, to in ((out / "base.apk", apk), (out / "role.apk", apk.with_name("HyperFluidDesktop.apk"))):
    run(find("zipalign.exe" if os.name == "nt" else "zipalign"), "-f", "4", base, out / "aligned.apk")
    run("java", "-jar", find("apksigner.jar"), "sign", "--ks", key, "--ks-pass", "pass:hyperfluid", "--v1-signing-enabled", "false", "--v4-signing-enabled", "false", "--out", to, out / "aligned.apk")
    print(f"{to} ({to.stat().st_size // 1024} KB)")
