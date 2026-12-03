"""Launch the public 3.0 preset in a capability-free Windows AppContainer."""
import argparse
import hashlib
import json
import msvcrt
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import sys
import tempfile
from datetime import datetime
from uuid import uuid4
from xml.etree import ElementTree as ET
from zipfile import ZipFile

HOST = Path(__file__).resolve().parent
ROOT = HOST.parent
sys.path.insert(0, str(HOST))
from pipeline_prep import prepare
from switch_pro import forward

ENGINE = ROOT / "engine" / "victory.exe"
WRAPPER = ROOT / "offline-run.exe"
SAMPLES = ("day-road", "night-road", "cheat-visit", "beach", "airport")
HIDDEN = sp.CREATE_NO_WINDOW
SYSTEM = Path(os.environ["SystemRoot"]) / "System32"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def checked_title(path):
    title = path.resolve(strict=True)
    hashes = read(HOST / "title.json")
    if title.name.lower() != "game_scarlett_master.exe" or any(
        not (title.parent / name).is_file() or digest(title.parent / name) != value
        for name, value in hashes.items()
    ):
        raise ValueError("游戏主程序或配套 DLL 与本版支持的 1.0.2.1 不匹配。请选择原游戏目录。")
    for name in ("levels.rpf", "common.rpf", "shaders.rpf", "script.rpf", "textures.rpf", "data", "pack"):
        if not (title.parent / name).exists():
            raise ValueError("游戏目录缺少 " + name)
    return title


def permissions(path, sid, access, inherit=False):
    ace = sid + ":" + ("(OI)(CI)" if inherit else "") + "(" + access + ")"
    result = sp.run([SYSTEM / "icacls.exe", str(path), "/grant:r", "*" + ace, "/Q"],
                    capture_output=True, creationflags=HIDDEN)
    if result.returncode:
        raise OSError("无法设置离线游戏的目录权限：" + str(path))


def grant_game(title, sid):
    # Do not inherit a grant over an arbitrary parent, which may also contain other games.
    permissions(title.parent, sid, "RX")
    hashes = read(HOST / "title.json")
    for file in title.parent.iterdir():
        if file.name in hashes or file.suffix.lower() == ".rpf" or file.name.lower() in (
            "appxmanifest.xml", "microsoftgame.config", "microsoft_gameconfig.bin", "resources.pri"):
            permissions(file, sid, "RX")
    for name in ("data", "pack"):
        permissions(title.parent / name, sid, "RX", True)


def load_options(home):
    options = read(home / "options.json")
    if options["place"] not in ("continue", *SAMPLES):
        raise ValueError("未知地点")
    for key, choices in {"res": ("1440","4k"), "dlss": ("off","quality","balanced","performance","dlaa"),
                         "fg": ("0","2","3","4"), "lang": ("zh-Hans","en-US","system")}.items():
        if options[key] not in choices:
            raise ValueError("不支持的设置：" + key)
    if options["dlss"] == "off" and options["fg"] != "0":
        raise ValueError("本版 NVIDIA 补帧需要先选择 DLSS 或 DLAA。")
    return options


def extract_sample(sample, dest):
    with ZipFile(ROOT / "sample-saves" / (sample + ".zip")) as z:
        for file in z.infolist():
            if not re.fullmatch(r"[0-9A-Fa-f]{8}/saves/[0-9A-Fa-f]{16}/[0-9a-f-]{36}/(?:SARC\d{4}|Player|SettingsProfileSettings)~[0-9a-f]+/v\d+/(0|1|manifest)",file.filename):
                raise ValueError("测试存档中存在未知文件")
            target = dest / file.filename
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("xb") as stream:
                stream.write(z.read(file))


def session(home, check_only=False, timeout=0):
    opts = load_options(home)
    title = checked_title(Path(opts["title"]))
    engine_hash = digest(ENGINE)
    base = read(HOST / "defaults.json")
    fields = ET.parse(HOST / "settings.xml").findall("group/field")
    settings = {}
    for field in fields:
        key = field.get("key")
        value = opts.get("advanced", {}).get(key)
        if value is None or value == "@":
            continue
        if value not in [item.split("=")[0] for item in field.get("values").split("|")]:
            raise ValueError("不支持的参数：" + key)
        settings["VICTORY_" + key] = "" if value == field.get("blank") else value
    if settings.get("VICTORY_RT_HW"):
        settings["VICTORY_RT_NATIVE"] = "1"
    if check_only:
        for name in SAMPLES:
            with tempfile.TemporaryDirectory(dir=home) as temp:
                extract_sample(name, Path(temp))
                if not list(Path(temp).glob("*/saves/*/*/SARC0015*/v*/manifest")):
                    raise ValueError("启动存档不完整")
        print("3.0 renderer, options, game directory and all sample saves OK",flush=True)
        return 0
    sid = sp.check_output([WRAPPER, "--sid"], text=True, creationflags=HIDDEN).strip()
    if not re.fullmatch(r"S-1-15-2(-\d+){7}",sid):
        raise ValueError("离线隔离环境未能建立")
    grant_game(title,sid)
    permissions(ENGINE.parent,sid,"RX",True)
    storage = home / "player"
    cache = storage / "cache"
    run = home / "sessions" / (datetime.now().strftime("%Y%m%d-%H%M%S-") + uuid4().hex[:6])
    for folder in (run,cache,storage/"data",run/"tmp"):
        folder.mkdir(parents=True,exist_ok=True)
    permissions(storage,sid,"M",True)
    permissions(run,sid,"M",True)
    place = opts["place"]
    last_file = home / "last-visit.txt"
    last = last_file.read_text().strip() if last_file.exists() else ""
    previous_data = storage / "visits" / last if re.fullmatch("[a-f0-9]{12}",last) else storage/"data"
    if place == "continue":
        data = previous_data
        data.mkdir(parents=True,exist_ok=True)
    else:
        data = storage / "visits" / uuid4().hex[:12]
        extract_sample(place,data)
        for prefs in previous_data.glob("*/saves/*/*/SettingsProfileSettings~*/v[0-9]*"):
            if not re.fullmatch("v[0-9]+",prefs.name): continue
            target = data / prefs.relative_to(previous_data)
            target.mkdir(exist_ok=True,parents=True)
            for name in ("0","1","manifest"):
                if (prefs/name).is_file(): shutil.copyfile(prefs/name,target/name)
    base.update(settings)
    base.update(VICTORY_DATA_DIR=str(data), VICTORY_CACHE_DIR=str(cache), VICTORY_LAUNCHER_SESSION=str(run),
                VICTORY_SWITCH_INPUT_FILE=str(run/"controller.state"))
    if opts["lang"] != "system":
        base["VICTORY_GAME_LOCALE"] = opts["lang"]
    if opts["res"]=="4k" and opts["dlss"]=="off":
        base.update(VICTORY_NATIVE_4K="1",VICTORY_RT_HEAP_MB="8000",VICTORY_SCENE_POOL_MB="1600")
    if opts.get("hdr"):
        base.update(VICTORY_HDR="1",VICTORY_HDR_TITLE=base.get("VICTORY_HDR_TITLE") or "1")
    env = {k:v for k,v in os.environ.items() if k.upper() in (
        "SYSTEMROOT","WINDIR","SYSTEMDRIVE","PROCESSOR_ARCHITECTURE","NUMBER_OF_PROCESSORS","COMSPEC",
        "LOCALAPPDATA","APPDATA","USERPROFILE","HOMEDRIVE","HOMEPATH","PROGRAMDATA","PROGRAMFILES",
        "PROGRAMFILES(X86)","PROGRAMW6432","ALLUSERSPROFILE","PUBLIC","USERNAME","USERDOMAIN")}
    env.update(PATH=str(SYSTEM),TEMP=str(run/"tmp"),TMP=str(run/"tmp"),VICTORY_HOME=str(storage),
               VICTORY_CACHE_DIR=str(cache),VICTORY_DATA_DIR=str(data),VICTORY_LAUNCHER_PICTURE="1",NO_COLOR="1")
    if opts["dlss"] != "off":
        sdk = home / "nvidia-sdk/Streamline/bin/x64"
        needed = ["nvngx_dlss.dll","sl.dlss.dll","sl.common.dll","sl.interposer.dll"]
        if opts["fg"] != "0":
            needed += ["nvngx_dlssg.dll","sl.dlss_g.dll","sl.reflex.dll","sl.pcl.dll"]
        if settings.get("VICTORY_DLSS_RR")=="1":
            needed += ["nvngx_dlssd.dll","sl.dlss_d.dll"]
        if any(not (sdk/name).is_file() for name in needed):
            raise ValueError("请先在启动器点击「获取 NVIDIA 组件」，或选择原生渲染。")
        permissions(sdk,sid,"RX",True)
        env["VICTORY_STREAMLINE_DIR"] = base["VICTORY_STREAMLINE_DIR"] = str(sdk)
    picture=dict(VICTORY_MENU_CONSOLE="series-x", VICTORY_MENU_RES=opts["res"], VICTORY_MENU_DLSS=opts["dlss"],
                 VICTORY_MENU_FRAMEGEN=opts["fg"], VICTORY_MENU_FG_TYPE="dlss")
    menu={**settings,**picture}
    config=storage/"victory-settings.txt"
    config.write_text("".join(k+"="+v+"\n" for k,v in menu.items()),encoding="utf8")
    cmd=[str(ENGINE),"play",str(title),"--res",opts["res"],"--dlss",opts["dlss"]]
    cmd+=["--framegen",opts["fg"],"--fg-type","dlss"] if opts["fg"]!="0" else ["--no-framegen-ready"]
    if settings.get("VICTORY_DLSS_RR") != "1":
        cmd.append("--no-ray-reconstruction")
    for k,v in base.items():
        if v: cmd.extend(["--set",k+"="+v])
    (run/"launch.json").write_text(json.dumps(dict(renderer=engine_hash, place=place, options=opts, data=str(data)),ensure_ascii=False,indent=2),encoding="utf8")
    (home/"session.txt").write_text(run.name,encoding="ascii")
    if opts.get("prewarm"):
        result=prepare(ROOT,run,run/"precompile.log",ENGINE,cmd,env,cache,engine_hash,menu,every_pipeline=True)
        if result: return result
    if timeout: # Unattended smoke on a separate desktop, never passed by the player UI.
        (run/"frames").mkdir()
        cmd.extend(["--set","VICTORY_CAPTURE_REQUESTS_ONLY=1","--set","VICTORY_CAPTURE_ON_REQUEST=1",
                    "--set","VICTORY_CAPTURE="+str(run/"frames"),"--set","VICTORY_WINDOW_OFFSCREEN=1","--set","VICTORY_FULLSCREEN=0",
                    "--set","VICTORY_MOUSE_CAPTURE=0","--set","VICTORY_BOOT_VIDEO_COVER=0"])
    if place!="continue":
        pending=last_file.with_suffix(".tmp")
        pending.write_text(data.name,encoding="ascii")
        pending.replace(last_file)
    pad=run/"controller.state"
    pad.write_bytes(bytes(32))
    helper=None if timeout else sp.Popen([sys.executable,"-I","-B",str(__file__),"--pad",str(pad),"--parent",str(os.getpid()),
                     *(["--cheats"] if opts.get("cheats") else [])],creationflags=HIDDEN)
    try:
        print("游戏已启动",flush=True)
        return sp.call([WRAPPER,str(timeout),ENGINE,sp.list2cmdline(cmd),ENGINE.parent,run/"game.log"],env=env)
    finally:
        if helper is not None:
            helper.terminate()
            helper.wait()
        print("游戏日志 "+str(run/"game.log"),flush=True)
        report(run)


def report(run):
    # Count measured base-frame intervals. A session total includes loading and menus.
    from array import array
    from math import ceil
    from heapq import nlargest
    times = array("I")
    log = run / "game.log"
    if not log.is_file(): return
    with log.open(encoding="utf8",errors="replace") as stream:
        for line in stream:
            match = re.search(r"base_frame_us=([0-9,]+)",line)
            if match:
                times.extend(x for x in (int(t) for t in match[1].split(",") if t) if 0 < x <= 4294967295)
    if not times: return
    slow = nlargest(ceil(len(times)/100),times)
    summary = dict(base_frames=len(times), average_fps=round(1e6*len(times)/sum(times),2),
                   one_percent_low=round(1e6*len(slow)/sum(slow),2),
                   over_100ms=sum(t>100000 for t in times), longest_ms=round(max(times)/1000,2),
                   coverage="记录到的基础帧，含加载和菜单")
    (run/"report.json").write_text(json.dumps(summary,indent=2,ensure_ascii=False),encoding="utf8")
    print("基础帧均值 {average_fps}，1% low {one_percent_low}，超过 100 ms 共 {over_100ms} 次（含加载）。".format(**summary),flush=True)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--home",type=Path)
    parser.add_argument("--check",action="store_true")
    parser.add_argument("--pad",type=Path)
    parser.add_argument("--parent",type=int,default=0)
    parser.add_argument("--cheats",action="store_true")
    parser.add_argument("--smoke-seconds",type=int,default=0)
    args=parser.parse_args()
    if args.pad:
        forward(HOST/"SDL3.dll",args.pad,0,parent_pid=args.parent,tour_cheats=args.cheats)
        return 0
    home=args.home.resolve()
    home.mkdir(exist_ok=True,parents=True)
    with (home/"active.lock").open("a+b") as lock:
        lock.seek(0)
        try: msvcrt.locking(lock.fileno(),msvcrt.LK_NBLCK,1)
        except OSError: raise RuntimeError("此目录已有游戏运行中。")
        return session(home,args.check,args.smoke_seconds)


if __name__=="__main__":
    sys.stdout.reconfigure(encoding="utf-8",errors="replace")
    sys.stderr.reconfigure(encoding="utf-8",errors="replace")
    try: sys.exit(main())
    except Exception as exc:
        print(str(exc),file=sys.stderr,flush=True)
        sys.exit(1)
