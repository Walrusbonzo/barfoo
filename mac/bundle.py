"""Makes barfoo.app of the program and the libraries it needs.

    bundle.py <program> <folder of setup-deps.sh> <barfoo.app>
"""
import glob, json, os, re, shutil, subprocess, sys

program, deps, app = sys.argv[1:]
top = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
env = os.path.realpath(deps + "/env")
contents = app + "/Contents"
libs, share, licences = contents + "/Frameworks", contents + "/Resources/share", contents + "/Resources/licenses"


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def needs(path):
    own = run("otool", "-D", path).splitlines()[1:]
    found = [l.split(" (")[0].strip() for l in run("otool", "-L", path).splitlines()[1:]]
    return [n for n in found if n not in own and not n.startswith(("/usr/lib/", "/System/"))]


def source(name, of):
    """The file that a library's name leads to."""
    base = os.path.basename(name)
    for p in ([name] if name.startswith("/") else []) + [os.path.join(os.path.dirname(of), base), f"{env}/lib/{base}"]:
        if os.path.exists(p):
            return os.path.realpath(p)
    raise SystemExit(f"bundle.py: {of} needs {name}, which isn't there")


shutil.rmtree(app, ignore_errors=True)
for d in (contents + "/MacOS", libs, share, licences):
    os.makedirs(d)
main = contents + "/MacOS/barfoo"
shutil.copy(program, main)

# The libraries, by the names they are asked for, each beside the others.
waiting, copied = [(os.path.abspath(program), main)], {}
# gdk-pixbuf reads BMP covers with a module, which it finds by a list (`within_bundle` in ui.rs names it).
bmp = "libpixbufloader-bmp.so"
copied[bmp] = f"{env}/lib/gdk-pixbuf-2.0/2.10.0/loaders/{bmp}"
shutil.copy(copied[bmp], f"{libs}/{bmp}")
os.chmod(f"{libs}/{bmp}", 0o755)
waiting.append((copied[bmp], f"{libs}/{bmp}"))
while waiting:
    original, copy = waiting.pop()
    for name in needs(original):
        base = os.path.basename(name)
        if base not in copied:
            src = source(name, original)
            copied[base] = src
            shutil.copy(src, f"{libs}/{base}")
            os.chmod(f"{libs}/{base}", 0o755)
            waiting.append((src, f"{libs}/{base}"))
        run("install_name_tool", "-change", name, f"@executable_path/../Frameworks/{base}", copy)
    if copy != main:
        run("install_name_tool", "-id", f"@executable_path/../Frameworks/{os.path.basename(copy)}", copy)
    # No way back to where it was built.
    for path in re.findall(r"cmd LC_RPATH\n.*\n\s*path (.*) \(offset", run("otool", "-l", copy)):
        run("install_name_tool", "-delete_rpath", path, copy)

# As gdk-pixbuf-query-loaders writes it, which may not run here. The path begins at Contents.
open(share + "/loaders.cache", "w").write(f"""\
"Frameworks/{bmp}"
"bmp" 5 "gdk-pixbuf" "BMP" "LGPL"
"image/bmp" "image/x-bmp" "image/x-MS-bmp" ""
"bmp" ""
"BM" "" 100

""")

# What GTK reads, and the icons it doesn't have.
os.makedirs(share + "/glib-2.0")
shutil.copytree(f"{env}/share/glib-2.0/schemas", share + "/glib-2.0/schemas")
run(f"{deps}/tools/bin/glib-compile-schemas", share + "/glib-2.0/schemas")
icons = share + "/icons/hicolor/scalable"
shutil.copytree(top + "/windows/icons", icons + "/actions")
os.makedirs(icons + "/apps")
shutil.copy(top + "/assets/barfoo.svg", icons + "/apps/org.barfoo.Player.svg")

# The app's icon.
iconset = os.path.dirname(os.path.abspath(app)) + "/barfoo.iconset"
shutil.rmtree(iconset, ignore_errors=True)
os.makedirs(iconset)
for size in (16, 32, 128, 256, 512):
    for scale in (1, 2):
        name = f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png"
        n = str(size * scale)
        run(f"{deps}/tools/bin/rsvg-convert", "-a", "-w", n, "-h", n, top + "/assets/barfoo.svg", "-o", f"{iconset}/{name}")
run("iconutil", "-c", "icns", iconset, "-o", contents + "/Resources/barfoo.icns")
shutil.rmtree(iconset)

# Licences: barfoo's own ported parts, what was built here, and the packages whose libraries are used.
for a, b in dict(Xiph="flac", WavPack="wavpack", truehd="truehd", DTS="dts", soxr="soxr", alac="alac", DST="dst").items():
    shutil.copy(f"{top}/COPYING.{a}", f"{licences}/{b}.txt")
for a, b in (("ffmpeg/COPYING.LGPLv2.1", "ffmpeg"), ("bluray/COPYING", "libbluray"), ("udfread/COPYING", "libudfread")):
    shutil.copy(f"{deps}/src/{a}", f"{licences}/{b}.txt")
used = {os.path.relpath(p, env) for p in copied.values()}
for meta in glob.glob(env + "/conda-meta/*.json"):
    d = json.load(open(meta))
    if used.isdisjoint(d["files"]):
        continue
    package = re.sub(r"\.(conda|tar\.bz2)$", "", d["fn"])
    texts = [f for f in sorted(glob.glob(f"{deps}/pkgs/**/{package}/info/licenses/**/*", recursive=True)) if os.path.isfile(f)]
    if not texts:
        print(f"bundle.py: no licence text with {d['name']} ({d.get('license')})")
    with open(f"{licences}/{d['name']}.txt", "w") as out:
        out.write(f"{d['name']} {d['version']}: {d.get('license')}\n")
        for f in texts:
            out.write("\n" + open(f, errors="replace").read())

# What it can open, and the oldest macOS that all parts run on.
config = open(top + "/src/config.rs").read()
audio = re.findall(r'"(\w+)"', re.search(r"AUDIO_EXTS.*?\];", config, re.S).group())
oldest = (11, 0)
for f in [main] + glob.glob(libs + "/*"):
    for v in re.findall(r"(?:minos|cmd LC_VERSION_MIN_MACOSX\n.*\n\s*version) (\d+)\.(\d+)", run("otool", "-l", f)):
        oldest = max(oldest, tuple(map(int, v)))
version = re.search(r'^version = "(.*)"', open(top + "/Cargo.toml").read(), re.M).group(1)
plist = open(top + "/mac/Info.plist").read()
for a, b in (("@VERSION@", version), ("@MINIMUM@", "%d.%d" % oldest), ("@EXTENSIONS@", "".join(f"<string>{e}</string>" for e in audio + ["m3u", "m3u8", "fpl"]))):
    plist = plist.replace(a, b)
open(contents + "/Info.plist", "w").write(plist)

run("codesign", "--force", "--deep", "--sign", "-", app)
print(f"{app}: barfoo {version}, {len(copied)} libraries, macOS {oldest[0]}.{oldest[1]} or later")
