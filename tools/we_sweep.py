#!/usr/bin/env python3
"""Temporary compatibility sweep (temp branch only). Tests downloaded Workshop wallpapers and
writes results only: no wallpaper files leave the runner."""
import json, os, re, struct, subprocess, sys, time
from pathlib import Path
from PIL import Image, ImageStat

corpus, out, probe, core, vprobe = map(Path, sys.argv[1:6])
out.mkdir(parents=True, exist_ok=True)
(out / "thumbs").mkdir(exist_ok=True)

def pkg_files(path):
    data = path.read_bytes()
    o = 0
    def u32():
        nonlocal o
        v = struct.unpack_from("<I", data, o)[0]; o += 4; return v
    def s():
        nonlocal o
        n = u32(); v = data[o:o+n].decode("utf-8", "replace"); o += n; return v
    s(); count = u32(); entries = []
    for _ in range(count):
        name = s(); off = u32(); size = u32(); entries.append((name, off, size))
    base = o
    return {n: data[base+off:base+off+size] for n, off, size in entries}

def read_files(d):
    files = {}
    pkg = d / "scene.pkg"
    if pkg.exists():
        try: files.update(pkg_files(pkg))
        except Exception as e: print("pkg parse failed", d.name, e)
    for f in d.rglob("*"):
        if f.is_file() and f.suffix in (".json", ".frag", ".vert", ".h", ".js", ".html"):
            rel = f.relative_to(d).as_posix()
            if rel not in files and f.stat().st_size < 4_000_000:
                files[rel] = f.read_bytes()
    return files

def scene_features(d, project):
    files = read_files(d)
    feats = set()
    sj = files.get(project.get("file", "scene.json")) or files.get("scene.json")
    blob = b"\n".join(files.values())
    if sj:
        try:
            scene = json.loads(sj.decode("utf-8", "replace"))
            for obj in scene.get("objects", []):
                if "particle" in obj: feats.add("particles")
                if "sound" in obj: feats.add("sound")
                if "text" in obj: feats.add("text")
                if "model" in obj and str(obj.get("model", "")).endswith(".mdl"): feats.add("3d-model")
                if obj.get("effects"): feats.add("effects")
                if "puppet" in json.dumps(obj).lower(): feats.add("puppet")
            if scene.get("camera", {}).get("paths") or scene.get("general", {}).get("cameraparallax"): feats.add("camera")
        except Exception: feats.add("bad-scene-json")
    if b'"script"' in blob or b".js\"" in blob: feats.add("script")
    if b"g_AudioSpectrum" in blob or b"engine.registerAudioBuffers" in blob: feats.add("audio-reactive")
    if b".mdl" in blob: feats.add("3d-model")
    if project.get("general", {}).get("properties"): feats.add("user-props")
    return sorted(feats)

def similarity(render, preview):
    try:
        a = Image.open(render).convert("RGB"); b = Image.open(preview); b.seek(0); b = b.convert("RGB")
    except Exception:
        return None, None, None
    def crop(im):
        w, h = im.size; tw = min(w, int(h * 16 / 9)); th = int(tw * 9 / 16)
        return im.crop(((w-tw)//2, (h-th)//2, (w-tw)//2+tw, (h-th)//2+th))
    a2, b2 = crop(a).resize((32, 18)), crop(b).resize((32, 18))
    diff = sum(abs(x-y) for p, q in zip(a2.getdata(), b2.getdata()) for x, y in zip(p, q)) / (32*18*3)
    std = sum(ImageStat.Stat(a).stddev) / 3
    thumb = Image.new("RGB", (640, 180))
    thumb.paste(crop(b).resize((320, 180)), (0, 0)); thumb.paste(crop(a).resize((320, 180)), (320, 0))
    return round(diff, 1), round(std, 1), thumb

results = []
for d in sorted(p for p in corpus.iterdir() if p.is_dir()):
    pj = d / "project.json"
    if not pj.exists(): continue
    try: project = json.loads(pj.read_text("utf-8", "replace"))
    except Exception: project = {}
    kind = str(project.get("type", "")).lower()
    title = (d / "title.txt").read_text("utf-8", "replace") if (d / "title.txt").exists() else ""
    row = {"id": d.name, "title": title, "type": kind, "status": "", "warnings": [], "features": []}
    preview = d / "steam_preview.jpg"
    if kind == "scene":
        row["features"] = scene_features(d, project)
        png = out / f"{d.name}.png"
        env = dict(os.environ, PROBE_OUT="640x360", RUST_LOG="warn", PROBE_AUDIO="sine")
        t0 = time.time()
        try:
            p = subprocess.run([str(probe), str(d), str(core), str(png), "60"], env=env, capture_output=True, text=True, timeout=300)
            err = p.stderr
            row["seconds"] = round(time.time() - t0, 1)
            row["warnings"] = sorted(set(l.split("PROBE_WARN: ", 1)[1].strip() for l in err.splitlines() if "PROBE_WARN: " in l)
                                     | set(re.sub(r"^.*?(WARN|ERROR) ", r"\1 ", l).strip() for l in err.splitlines() if re.search(r"\b(WARN|ERROR)\b", l) and "PROBE_WARN" not in l))[:40]
            if p.returncode != 0 or not png.exists():
                row["status"] = "crash"; row["error"] = err[-1500:]
            else:
                diff, std, thumb = similarity(png, preview)
                row["diff"], row["stddev"] = diff, std
                if thumb:
                    thumb.save(out / "thumbs" / f"{d.name}.jpg", quality=70)
                    import base64, io
                    buf = io.BytesIO(); thumb.resize((480, 135)).save(buf, "JPEG", quality=60)
                    print("THUMB", d.name, base64.b64encode(buf.getvalue()).decode())
                row["status"] = "blank" if std is not None and std < 2 else "rendered"
                if row["status"] == "blank":
                    q = subprocess.run([str(probe), str(d), str(core), str(png) + ".nofx.png", "60"], env=dict(env, PROBE_LIST="1", PROBE_NOFX="1"), capture_output=True, text=True, timeout=300)
                    print("BLANKDEBUG", d.name, q.stderr[-6000:])
                    if Path(str(png) + ".nofx.png").exists():
                        print("BLANKNOFX std", sum(ImageStat.Stat(Image.open(str(png) + ".nofx.png").convert("RGB")).stddev) / 3)
                for w in row["warnings"]:
                    m = re.search(r"parse error in workshop/\d+/effects/([\w-]+)", w)
                    if m:
                        files = read_files(d)
                        for name, data in files.items():
                            if f"/{m.group(1)}" in name and name.endswith((".frag", ".vert", ".json")):
                                print("EFFECTSRC", d.name, name, data[:8000].decode("utf-8", "replace"))
                        print("ERRFULL", w)
                png.unlink()
        except subprocess.TimeoutExpired:
            row["status"] = "timeout"
    elif kind == "video":
        f = d / project.get("file", "")
        row["file_ext"] = f.suffix.lower(); row["mb"] = round(f.stat().st_size / 1e6, 1) if f.exists() else None
        try:
            p = subprocess.run([str(vprobe), str(f)], capture_output=True, text=True, timeout=60)
            row["status"] = "plays" if p.returncode == 0 else "no-frames"
            row["error"] = (p.stdout + p.stderr)[-600:] if p.returncode else ""
        except subprocess.TimeoutExpired:
            row["status"] = "timeout"
    elif kind == "web":
        files = read_files(d)
        blob = b"\n".join(files.values())
        feats = []
        for k, pat in [("audio", b"wallpaperRegisterAudioListener"), ("props", b"wallpaperPropertyListener"), ("webgl", b"getContext(\"webgl"), ("webgl", b"getContext('webgl"), ("video", b"<video"), ("media", b"wallpaperRegisterMediaStatusListener"), ("paused", b"setPaused"), ("cue", b"wallpaperRequestRandomFileForProperty"), ("remote-url", b"http://"), ("remote-url", b"https://")]:
            if pat in blob and k not in feats: feats.append(k)
        row["features"] = feats
        row["status"] = "has-entry" if (d / project.get("file", "index.html")).exists() else "missing-entry"
    else:
        row["status"] = "other-type"
    print(json.dumps({k: row[k] for k in ("id", "type", "status", "features")}), row.get("diff"), len(row["warnings"]), flush=True)
    results.append(row)

(out / "results.json").write_text(json.dumps(results, indent=1))
from collections import Counter
summary = {"by_type": {}, "warnings": Counter()}
for r in results:
    summary["by_type"].setdefault(r["type"], Counter())[r["status"]] += 1
    for w in r["warnings"]:
        summary["warnings"][re.sub(r"\d+", "N", w)[:160]] += 1
lines = ["# by type"] + [f"{t}: {dict(c)}" for t, c in summary["by_type"].items()]
lines += ["", "# warnings (count of wallpapers)"] + [f"{n:4d}  {w}" for w, n in summary["warnings"].most_common(200)]
(out / "summary.txt").write_text("\n".join(lines))
print("\n".join(lines[:60]))
