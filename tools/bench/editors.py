"""Compares how fast several Windows editors open the same files.

    python tools/bench/editors.py --work DIR [--runs 3] [--sizes 100KB,10MB,...] [--editors myedit,npp,...]

Each run starts the editor with one file on a separate, hidden Windows
desktop (nothing takes the focus) inside a job object, and measures:

* shown:   from process creation until one of its windows has the file name
           in its title;
* settled: until the whole process tree stops using the CPU (less than 20 %
           of one core for one second), i.e. the file is loaded;
* memory:  peak private memory (commit) of the process tree. Pages of a
           memory-mapped file belong to the system cache and do not count.

The files are read once before measuring, so all editors start with a warm
cache, and the order of the editors rotates in every round. My Edit and
VS Code use an empty temporary profile; Notepad++ and EmEditor, the settings
of the user.
"""
import argparse, ctypes as C, json, os, re, shutil, statistics, struct, sys, time
from ctypes import wintypes as W
from pathlib import Path

k = C.WinDLL("kernel32", use_last_error=True)
u = C.WinDLL("user32", use_last_error=True)
g = C.WinDLL("gdi32")
for f in (k.CreateJobObjectW, u.CreateDesktopW, u.GetWindowDC, g.CreateCompatibleDC, g.CreateCompatibleBitmap):
    f.restype = C.c_void_p
u.CreateDesktopW.argtypes = [W.LPCWSTR, C.c_void_p, C.c_void_p, W.DWORD, W.DWORD, C.c_void_p]
u.SetThreadDesktop.argtypes = [C.c_void_p]
ENUM = C.WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)
u.EnumDesktopWindows.argtypes = [C.c_void_p, ENUM, W.LPARAM]
k.AssignProcessToJobObject.argtypes = [C.c_void_p, C.c_void_p]
k.TerminateJobObject.argtypes = [C.c_void_p, W.UINT]
k.QueryInformationJobObject.argtypes = [C.c_void_p, C.c_int, C.c_void_p, W.DWORD, C.c_void_p]
k.ResumeThread.argtypes = k.CloseHandle.argtypes = [C.c_void_p]


class SI(C.Structure):
    _fields_ = [("cb", W.DWORD), ("r", W.LPWSTR), ("desktop", W.LPWSTR), ("title", W.LPWSTR)] + \
        [(n, W.DWORD) for n in "x y w h cx cy fill flags".split()] + \
        [("show", W.WORD), ("cb2", W.WORD), ("r2", C.c_void_p), ("i", W.HANDLE), ("o", W.HANDLE), ("e", W.HANDLE)]


class PI(C.Structure):
    _fields_ = [("p", W.HANDLE), ("t", W.HANDLE), ("pid", W.DWORD), ("tid", W.DWORD)]


class MEM(C.Structure):
    _fields_ = [("n", W.DWORD), ("load", W.DWORD)] + [(x, C.c_uint64) for x in "total avail a b c d e".split()]


k.CreateProcessW.argtypes = [W.LPCWSTR, W.LPWSTR, C.c_void_p, C.c_void_p, W.BOOL, W.DWORD, C.c_void_p, W.LPCWSTR,
                             C.POINTER(SI), C.POINTER(PI)]


def available():
    m = MEM(n=C.sizeof(MEM))
    k.GlobalMemoryStatusEx(C.byref(m))
    return m.avail


def idle(limit=0.15, seconds=1.5):
    """Waits until the rest of the computer is quiet, so other programs do not distort a run."""
    def times():
        a, b, c = C.c_uint64(), C.c_uint64(), C.c_uint64()
        k.GetSystemTimes(C.byref(a), C.byref(b), C.byref(c))
        return a.value, b.value + c.value
    for _ in range(400):
        i0, t0 = times()
        time.sleep(seconds)
        i1, t1 = times()
        if 1 - (i1 - i0) / max(t1 - t0, 1) < limit:
            return
    raise TimeoutError("the computer is too busy to measure")


def job_cpu(job):
    b = (C.c_byte * 48)()
    k.QueryInformationJobObject(job, 1, b, 48, None)
    user, kern = struct.unpack_from("qq", b)
    return (user + kern) / 1e7


def job_peak(job):
    b = (C.c_byte * 144)()
    k.QueryInformationJobObject(job, 9, b, 144, None)
    return struct.unpack_from("Q", b, 136)[0]


def windows(desk):
    out = []

    def cb(h, _):
        if u.IsWindowVisible(h):
            s = C.create_unicode_buffer(600)
            u.InternalGetWindowText(h, s, 600)
            if s.value:
                out.append((h, s.value))
        return True
    u.EnumDesktopWindows(desk, ENUM(cb), 0)
    return out


def shot(hwnd, path):
    """PNG of a window, to check by eye that the file is really there."""
    from PIL import Image
    r = W.RECT()
    u.GetWindowRect(W.HWND(hwnd), C.byref(r))
    w, h = r.right - r.left, r.bottom - r.top
    if w <= 0 or h <= 0:
        return
    dc = u.GetWindowDC(W.HWND(hwnd))
    mem = g.CreateCompatibleDC(C.c_void_p(dc))
    bmp = g.CreateCompatibleBitmap(C.c_void_p(dc), w, h)
    g.SelectObject(C.c_void_p(mem), C.c_void_p(bmp))
    u.PrintWindow(W.HWND(hwnd), C.c_void_p(mem), 2)
    hd = struct.pack("IiiHHIIiiII", 40, w, -h, 1, 32, 0, 0, 0, 0, 0, 0)
    buf = C.create_string_buffer(w * h * 4)
    g.GetDIBits(C.c_void_p(mem), C.c_void_p(bmp), 0, h, buf, C.create_string_buffer(hd, 40), 0)
    Image.frombuffer("RGB", (w, h), buf, "raw", "BGRX", 0, 1).save(path)
    g.DeleteObject(C.c_void_p(bmp))
    g.DeleteDC(C.c_void_p(mem))


LA = Path(os.environ["LOCALAPPDATA"])
ROOT = Path(__file__).resolve().parents[2]
EDITORS = {
    "myedit": ("My Edit", ROOT / "target/release/myedit.exe"),
    "npp": ("Notepad++", Path(r"C:\Program Files\Notepad++\notepad++.exe")),
    "emeditor": ("EmEditor", LA / "Programs/EmEditor/EmEditor.exe"),
    "vscode": ("VS Code", LA / "Programs/Microsoft VS Code/Code.exe"),
}


def command(ed, exe, file, prof):
    """Prepares the profile; returns (command line, environment changes)."""
    if ed != "vscode":
        shutil.rmtree(prof, ignore_errors=True)
    prof.mkdir(parents=True, exist_ok=True)
    q = f'"{exe}"'
    if ed == "myedit":
        (prof / "MyEdit").mkdir()
        (prof / "MyEdit/settings.json").write_text('{"check_updates": false}')
        return f'{q} "{file}"', {"APPDATA": str(prof), "LOCALAPPDATA": str(prof)}
    if ed == "npp":
        # The user's settings, without the update check in the middle of a run.
        xml = (Path(os.environ["APPDATA"]) / "Notepad++/config.xml").read_text(encoding="utf-8")
        xml = re.sub(r'(name="noUpdate"[^>]*>)[^<]*', r"\1yes", xml)
        xml = re.sub(r'nextUpdateDate="\d+"', 'nextUpdateDate="20990101"', xml)
        (prof / "config.xml").write_text(xml, encoding="utf-8")
        return f'{q} -multiInst -nosession -settingsDir="{prof}" "{file}"', {}
    if ed == "emeditor":
        return f'{q} /sp "{file}"', {}
    (prof / "User").mkdir(exist_ok=True)
    (prof / "User/settings.json").write_text(json.dumps({
        "update.mode": "none", "telemetry.telemetryLevel": "off", "workbench.startupEditor": "none",
        "window.restoreWindows": "none", "extensions.autoUpdate": False}))
    return (f'{q} --new-window --disable-workspace-trust --skip-welcome --skip-release-notes '
            f'--user-data-dir "{prof}" --extensions-dir "{prof}\\ext" "{file}"'), {}


def start(cmd, env, work, dname):
    """Starts `cmd` on the desktop `dname`, inside its own job object."""
    e = {**os.environ, **env}
    e.pop("ELECTRON_RUN_AS_NODE", None)
    block = C.create_unicode_buffer("".join(f"{a}={b}\0" for a, b in e.items()) + "\0")
    job = k.CreateJobObjectW(None, None)
    limits = (C.c_byte * 144)()
    struct.pack_into("I", limits, 16, 0x2000)      # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    k.SetInformationJobObject(C.c_void_p(job), 9, limits, 144)
    si, pi = SI(cb=C.sizeof(SI), desktop=dname), PI()
    if not k.CreateProcessW(None, C.create_unicode_buffer(cmd), None, None, False, 0x404, block, str(work),
                            C.byref(si), C.byref(pi)):
        raise C.WinError(C.get_last_error())
    k.AssignProcessToJobObject(job, pi.p)
    t0 = time.perf_counter()
    k.ResumeThread(pi.t)
    return job, pi, t0


def run(ed, file, work, desk, dname, png=None, timeout=60):
    exe = EDITORS[ed][1]
    cmd, env = command(ed, exe, file, work / "profiles" / ed)
    idle()
    job, pi, t0 = start(cmd, env, work, dname)
    shown = hwnd = None
    cpu, tcpu, busy, note = 0.0, t0, 0.0, ""
    while True:
        time.sleep(0.005)
        now = time.perf_counter()
        if shown is None:
            for h, t in windows(desk):
                if file.name in t:
                    shown, hwnd = now - t0, h
                    break
        if now - tcpu >= 0.1:
            c = job_cpu(job)
            # Windows counts in steps of 15.6 ms: one step alone may be 1 ms of work.
            if c - cpu > 0.2 * (now - tcpu):
                busy = now - t0
            cpu, tcpu = c, now
        if shown is not None and now - t0 - max(busy, shown) > 1.0:
            break
        if now - t0 > timeout:
            note = "timeout"
            break
        if available() < 500e6:
            note = "out of memory"
            break
    titles = [t for _, t in windows(desk)]
    if png:
        for i, (h, t) in enumerate(windows(desk)):
            if h == hwnd or i < 3:
                shot(h, f"{png}-{i}.png")
    res = {"editor": ed, "file": file.name, "size": file.stat().st_size, "shown": shown,
           "settled": max(busy, shown or 0), "peak": job_peak(job), "cpu": cpu, "note": note, "titles": titles[:4]}
    if ed == "emeditor" and hwnd:      # it uses the normal profile: close it cleanly
        u.PostMessageW(W.HWND(hwnd), 0x10, 0, 0)
        k.WaitForSingleObject(pi.p, 4000)
    k.TerminateJobObject(job, 1)
    for h in (pi.t, pi.p, job):
        k.CloseHandle(h)
    time.sleep(0.4)
    return res


UNITS = {"KB": 10**3, "MB": 10**6, "GB": 10**9}


NEEDLE = "aguja-unica-7f3a"     # only on the last line, see search.py
NEEDLE_LINE = f"\n2026-12-26 11:00:00.000 ERROR [worker-00] {NEEDLE}\n".encode()


def make(path, size):
    """Synthetic log: about 100 bytes a line, with NEEDLE on the last one."""
    if path.exists() and path.stat().st_size == size + len(NEEDLE_LINE):
        return
    with open(path, "wb") as f:
        n = done = 0
        while done < size:
            b = "".join(f"2026-12-26 10:{i // 60 % 60:02}:{i % 60:02}.{i % 1000:03} INFO  [worker-{i % 16:02}] request "
                        f"id={i:010} user={i * 7919 % 100003:06} status=200 time={i * 31 % 977:03}ms\n"
                        for i in range(n, n + 20000)).encode()
            b = b[: size - done] if size - done < len(b) else b
            f.write(b)
            n += 20000
            done += len(b)
        f.write(NEEDLE_LINE)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", type=Path, required=True)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--sizes", default="100KB,10MB,100MB,1GB,5GB")
    ap.add_argument("--editors", default=",".join(EDITORS))
    a = ap.parse_args()
    a.work.mkdir(parents=True, exist_ok=True)
    dname = f"myedit-bench-{os.getpid()}"
    desk = u.CreateDesktopW(dname, None, None, 0, 0x10000000, None)
    if not desk:
        raise C.WinError(C.get_last_error())
    u.SetThreadDesktop(desk)
    eds, res = a.editors.split(","), []
    small = a.work / "warmup.log"
    make(small, 1000)
    for ed in eds:                      # first start of each program and profile: not measured
        run(ed, small, a.work, desk, dname)
    for s in a.sizes.split(","):
        f = a.work / f"bench-{s}.log"
        make(f, int(float(s[:-2]) * UNITS[s[-2:]]))
        with open(f, "rb") as h:
            while h.read(1 << 24):
                pass
        for r in range(a.runs):
            for ed in eds[r % len(eds):] + eds[:r % len(eds)]:
                x = run(ed, f, a.work, desk, dname, a.work / f"{s}-{ed}" if r == 0 else None)
                res.append(x)
                print(f"{s:>6} {ed:9} shown {x['shown'] or -1:6.2f} s  settled {x['settled']:6.2f} s  "
                      f"peak {x['peak'] / 1e6:7.0f} MB  cpu {x['cpu']:5.2f}  {x['note']} {x['titles']}", flush=True)
        (a.work / "results.json").write_text(json.dumps(res, indent=1))
    print("\n| File | " + " | ".join(EDITORS[e][0] for e in eds) + " |\n|---|" + "---:|" * len(eds))
    for key, unit, div in (("shown", "s", 1), ("settled", "s", 1), ("peak", "MB", 1e6)):
        for s in a.sizes.split(","):
            cells = []
            for ed in eds:
                v = [x for x in res if x["editor"] == ed and x["file"] == f"bench-{s}.log"]
                ok = [x[key] / div for x in v if x[key] is not None and not x["note"]]
                cells.append(f"{statistics.median(ok):.{0 if div > 1 else 2}f} {unit}" if len(ok) == len(v) else "-")
            print(f"| {key} {s} | " + " | ".join(cells) + " |")


if __name__ == "__main__":
    sys.exit(main())
