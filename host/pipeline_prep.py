"""Prepare local 3.0 pipelines under the caller's existing offline session lock."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import time


def snapshot(cache, title, exe, build_hash, cmd, profile_options):
    # Per-session paths (including the private controller's random filename) do
    # not influence generated shaders. Keep render switches and the executable path.
    paths = {"VICTORY_LAUNCHER_SESSION", "VICTORY_SWITCH_INPUT_FILE", "VICTORY_KEYS_FILE",
             "VICTORY_DATA_DIR", "VICTORY_CACHE_DIR", "VICTORY_CAPTURE"}
    options = [arg for arg in cmd if arg != "--set" and arg.partition("=")[0] not in paths]
    folders = cache / "pipelines"
    try:
        driver = subprocess.check_output(
            [str(Path(os.environ["SystemRoot"]) / "System32/nvidia-smi.exe"),
             "--query-gpu=uuid,driver_version", "--format=csv,noheader"], timeout=5,
            creationflags=subprocess.CREATE_NO_WINDOW, stderr=subprocess.DEVNULL).decode().strip()
        if not driver:
            return None
        digest = hashlib.sha256()
        def note(value):
            digest.update(json.dumps(value, sort_keys=True).encode() + b"\n")
        note([str(exe), build_hash, driver, options, profile_options])
        # The native shader pass discovers programs and shader packs below title.parent.
        # Scanning metadata also catches a title/content update that kept the exe.
        for f in sorted(title.parent.rglob("*")):
            if f.is_file():
                s = f.stat()
                note([str(f.relative_to(title.parent)), s.st_size, s.st_mtime_ns])
        # The renderer selects these exact early/slow sets; their line order and
        # timings do not affect eligibility. Also key on its own completion records.
        for name in ("early-pipelines.txt", "slow-pipelines.txt", "static-samplers.txt",
                     "warm-done.txt", "warm-bad.txt", "precompile-done.txt"):
            p = folders / name
            if name in ("early-pipelines.txt", "slow-pipelines.txt"):
                rows = (p.read_bytes().splitlines() if p.exists() else [])
                note([name, sorted({row.split()[0].hex() for row in rows if row.split()})])
            else:
                note([name, hashlib.sha256(p.read_bytes()).hexdigest() if p.exists() else None])
        for name in ("known-pipelines.bin", "known-shaders.bin", "host-pipelines.bin"):
            s = (folders / name).stat()
            note([name, s.st_size, s.st_mtime_ns])
            if not s.st_size:
                return None
        # These are the cache entry folders. Their timestamps change on eviction,
        # publication or replacement of a translation.
        shards = sorted(p for p in (cache / "shaders").iterdir() if p.is_dir())
        if not shards:
            return None
        for p in shards:
            note([p.name, p.stat().st_mtime_ns])
        return digest.hexdigest()
    except (OSError, UnicodeError, subprocess.SubprocessError):
        return None


def prepare(root, run, log, exe, cmd, env, cache, build_hash, profile_options, every_pipeline=False):
    scope = "all-known" if every_pipeline else "drawn-and-compute"
    stamp = cache / ("launcher-precompile-all-v1.json" if every_pipeline else "launcher-precompile-v1.json")
    title = Path(cmd[2])
    started = time.monotonic()
    current = snapshot(cache, title, exe, build_hash, cmd, profile_options)
    try:
        previous = json.loads(stamp.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        previous = {}
    if current and isinstance(previous, dict) and previous.get("snapshot") == current:
        report = dict(status="reused", seconds=round(time.monotonic()-started, 2),
                      previous_log=previous.get("log"), cache=str(cache), exit_code=0)
        print("Pipeline prep: reused", flush=True)
    else:
        print(f"Pipeline prep: start {log}", flush=True)
        args = [cmd[0], "precompile", *cmd[2:]]
        if every_pipeline:
            args.append("--every-pipeline")
        with subprocess.Popen([root / "offline-run.exe", "0", exe, subprocess.list2cmdline(args),
                               exe.parent, log], env=env) as worker:
            offset = 0
            while True:
                try:
                    code = worker.wait(timeout=4)
                    break
                except subprocess.TimeoutExpired:
                    pass
                if log.is_file():
                    with log.open("rb") as source:
                        source.seek(offset)
                        lines = source.read().splitlines(keepends=True)
                    progress = None
                    for line in lines:
                        if not line.endswith(b"\n"):
                            break
                        offset += len(line)
                        match = re.match(rb"^(Shaders|Pipelines|Library)\s+([\d,]+) / ([\d,]+)", line)
                        if match:
                            progress = " ".join(part.decode("ascii") for part in match.groups())
                            eta = re.search(rb"\bETA (\d+(?::\d{2}){1,2})\b", line)
                            if eta:
                                progress += " " + eta[1].decode("ascii")
                    if progress:
                        print(f"Pipeline prep: progress {progress}", flush=True)
        report = dict(status="finished" if code == 0 else "failed", seconds=round(time.monotonic()-started, 2),
                      log=str(log), cache=str(cache), exit_code=code)
        # The native command may exit normally with no device or no pipelines.
        # Only a completed library pass is reusable. Keep refusals visible.
        complete_library = False
        crashed = None
        if log.is_file():
            with log.open(encoding="utf-8", errors="replace") as stream:
                for line in stream:
                    if line.startswith(("Shaders: ", "Pipelines: ", "Library: ")):
                        report[line.partition(":")[0].lower()] = line.strip()
                    crashes = re.search(r", ([\d,]+) ended (?:its|their) process,", line)
                    if crashes:
                        crashed = int(crashes[1].replace(",", ""))
                    counts = re.match(r"^Library: ([\d,]+) of ([\d,]+) stored\.", line)
                    if counts:
                        stored, expected = (int(value.replace(",", "")) for value in counts.groups())
                        complete_library = stored > 0 and stored == expected
        if code == 0 and complete_library and crashed == 0:
            after = snapshot(cache, title, exe, build_hash, cmd, profile_options)
            if after:
                tmp = stamp.with_suffix(".tmp")
                tmp.write_text(json.dumps(dict(snapshot=after, log=str(log))), encoding="utf-8")
                tmp.replace(stamp)
        elif code == 0:
            report["status"] = "partial"
        print(f"Pipeline prep: {report['status']} {report['seconds']}", flush=True)
    report["scope"] = scope
    (run / "prepare.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report["exit_code"]
