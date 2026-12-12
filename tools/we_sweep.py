#!/usr/bin/env python3
"""Temporary compatibility sweep (temp branch only). Tests downloaded Workshop wallpapers and
writes results only: no wallpaper files leave the runner."""
import json, os, re, struct, subprocess, sys, time
from pathlib import Path
from PIL import Image, ImageStat

corpus, out, probe, core, vprobe = map(Path, sys.argv[1:6])
out.mkdir(parents=True, exist_ok=True)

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
            err = re.sub(r"\x1b\[[0-9;]*m", "", err)
            joined, cur = [], None
            for l in err.splitlines():
                if l.startswith("TPSHAPE "):
                    print("TPSHAPE", d.name, l[8:20000]); continue
                if re.search(r"\b(WARN|ERROR)\b", l) or "PROBE_WARN: " in l:
                    cur = l.split("PROBE_WARN: ", 1)[1] if "PROBE_WARN: " in l else re.sub(r"^.*?(WARN|ERROR) ", r"\1 ", l)
                    joined.append(cur.strip())
                elif joined and l.strip() and not re.match(r"^\d{4}-\d\d-\d\dT", l) and len(joined[-1]) < 1500:
                    joined[-1] += " | " + l.strip()
            row["warnings"] = sorted(set(joined))[:60]
            if p.returncode != 0 or not png.exists():
                row["status"] = "crash"; row["error"] = err[-1500:]
            else:
                diff, std, thumb = similarity(png, preview)
                row["diff"], row["stddev"] = diff, std
                row["status"] = "blank" if std is not None and std < 2 else "rendered"
                if row["status"] == "blank":
                    q = subprocess.run([str(probe), str(d), str(core), str(png) + ".nofx.png", "60"], env=dict(env, PROBE_NOFX="1", PROBE_LIST="1"), capture_output=True, text=True, timeout=300)
                    print("BLANKLAYERS", d.name, " | ".join(l.strip() for l in re.sub(r"\x1b\[[0-9;]*m", "", q.stderr).splitlines() if "TPSHAPE" not in l)[-4000:])
                    try:
                        allf = pkg_files(d / "scene.pkg") if (d / "scene.pkg").exists() else {}
                        for f in d.rglob("*.tex"):
                            allf.setdefault(f.relative_to(d).as_posix(), f.read_bytes())
                        vids = [k for k, v in allf.items() if k.endswith(".tex") and 0 <= v.find(b"ftyp") < 4096]
                        print("VIDEOTEX", d.name, len(vids))
                    except Exception as e:
                        print("VIDEOTEX", d.name, "error", e)
                    nofx = Path(str(png) + ".nofx.png")
                    if nofx.exists():
                        print("BLANK", d.name, "without effects stddev", round(sum(ImageStat.Stat(Image.open(nofx).convert("RGB")).stddev) / 3, 1))
                        nofx.unlink()
                scene = None
                for w in row["warnings"]:
                    print("WARNFULL", d.name, w[:1500])
                    sw = re.search(r"Invalid swizzle for vector .*? at `(\w+)\.", w)
                    if sw:
                        files = read_files(d)
                        for k, v in files.items():
                            if k.endswith((".frag", ".vert")):
                                for line in v.decode("utf-8", "replace").splitlines():
                                    if re.search(r"\b(vec\d|float\d?|varying|uniform|#define)\b.*\b" + sw.group(1) + r"\b", line) and "=" not in line.split(sw.group(1))[0]:
                                        print("SWIZDECL", d.name, k, line.strip()[:160])
                    m = re.search(r"SceneScript '(.+?)/(\w+)' skipped", w)
                    if m:
                        # Only the names a failing script calls (no script text): which API is missing.
                        if scene is None:
                            files = read_files(d)
                            try: scene = json.loads((files.get(project.get("file", "scene.json")) or b"{}").decode("utf-8", "replace"))
                            except Exception: scene = {}
                        names = set()
                        def walk(o):
                            if isinstance(o, dict):
                                if isinstance(o.get("script"), str): names.update(re.findall(r"([A-Za-z_$][\w$]*)\s*\(", o["script"]))
                                for v in o.values(): walk(v)
                            elif isinstance(o, list):
                                for v in o: walk(v)
                        for obj in scene.get("objects", []):
                            if str(obj.get("name")) == m.group(1): walk(obj)
                        at = re.search(r"\(__slot\d+:(\d+):(\d+)\)", w)
                        for obj in scene.get("objects", []):
                            pv = obj.get(m.group(2)) if str(obj.get("name")) == m.group(1) else None
                            if at and isinstance(pv, dict) and isinstance(pv.get("script"), str):
                                ln, col = int(at.group(1)) - 2, int(at.group(2))
                                lines = pv["script"].split("\n")
                                if 1 <= ln <= len(lines):
                                    L = lines[ln - 1]
                                    print("SCRIPTAT", d.name, m.group(2), repr(L[max(0, col - 120):col + 40]), "^", col)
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
