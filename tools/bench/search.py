"""Compares how fast several Windows editors search inside an open file.

    python tools/bench/search.py --work DIR [--sizes 10MB,100MB,1GB] [--editors ...]

The files are those of editors.py: the text searched for is only on the last
line, so every editor has to go through the whole file. Default search of
each one (plain text, ignoring case). Each editor searches 5 times, always
from the start of the file, and the median is reported:

* My Edit: a macro that runs right after opening, `document.selection.Find`;
* EmEditor: the EE_FIND message of its public plug-in SDK;
* Notepad++: its own Find dialog, "Find Next" button;
* VS Code: its find box, from typing the text to "1 of 1" (it includes the
  short pause the editor makes before it starts searching).

Needs `pip install websockets` for VS Code.
"""
import argparse, ctypes as C, json, os, statistics, sys, time, urllib.request
from ctypes import wintypes as W
from pathlib import Path

import editors as E

u = E.u
u.SendMessageW.argtypes = [W.HWND, W.UINT, C.c_void_p, C.c_void_p]
u.SendMessageW.restype = C.c_ssize_t
u.PostMessageW.argtypes = [W.HWND, W.UINT, C.c_void_p, C.c_void_p]
u.FindWindowExW.argtypes = [W.HWND, W.HWND, W.LPCWSTR, W.LPCWSTR]
u.FindWindowExW.restype = W.HWND
u.GetDlgItem.argtypes = [W.HWND, C.c_int]
u.GetDlgItem.restype = W.HWND
REPEAT = 5

MACRO = """var t = [], hits = 0;
for (var i = 0; i < %d; i++) {
    document.selection.StartOfDocument(false);
    var a = new Date().getTime();
    if (document.selection.Find("%s", eeFindNext | eeFindReplaceQuiet)) hits++;
    t.push(new Date().getTime() - a);
}
var fso = new ActiveXObject("Scripting.FileSystemObject");
var f = fso.CreateTextFile("%s", true);
f.Write(hits + ";" + t.join(","));
f.Close();
"""


def wait(cond, timeout, what):
    end = time.time() + timeout
    while time.time() < end:
        r = cond()
        if r:
            return r
        time.sleep(0.02)
    raise TimeoutError(what)


def window(desk, text):
    return next((h for h, t in E.windows(desk) if text in t), None)


def settle(job):
    """Waits until the editor has finished loading the file."""
    last, quiet = E.job_cpu(job), 0
    for _ in range(600):
        time.sleep(0.1)
        c = E.job_cpu(job)
        quiet = quiet + 1 if c - last < 0.01 else 0
        last = c
        if quiet >= 10:
            return


def macro(ed, file, work, desk, dname):
    out, js = work / "macro-out.txt", work / "search.jsee"
    out.unlink(missing_ok=True)
    js.write_text(MACRO % (REPEAT, E.NEEDLE, out.as_posix()), encoding="utf-8")
    prof = work / "profiles" / ed
    cmd, env = E.command(ed, E.EDITORS[ed][1], file, prof)
    (prof / "MyEdit/macros.json").write_text(json.dumps({"on_open": [str(js)]}))
    job, _, _ = E.start(cmd, env, work, dname)
    try:
        wait(lambda: out.exists() and out.stat().st_size, 180, "macro result")
        time.sleep(0.3)
        hits, times = out.read_text().split(";")
        return int(hits), [int(x) / 1000 for x in times.split(",")]
    finally:
        E.k.TerminateJobObject(job, 1)


def emeditor(ed, file, work, desk, dname):
    cmd, env = E.command(ed, E.EDITORS[ed][1], file, work / "profiles" / ed)
    job, pi, _ = E.start(cmd, env, work, dname)
    try:
        main = wait(lambda: window(desk, file.name), 120, "window")
        settle(job)
        k = E.k
        k.VirtualAllocEx.restype = C.c_void_p
        k.VirtualAllocEx.argtypes = [C.c_void_p, C.c_void_p, C.c_size_t, W.DWORD, W.DWORD]
        k.WriteProcessMemory.argtypes = k.ReadProcessMemory.argtypes = [
            C.c_void_p, C.c_void_p, C.c_void_p, C.c_size_t, C.c_void_p]
        mem = k.VirtualAllocEx(pi.p, None, 4096, 0x3000, 4)
        text = C.create_unicode_buffer(E.NEEDLE)
        k.WriteProcessMemory(pi.p, mem, text, C.sizeof(text), None)
        pos, hits, times = (C.c_int64 * 2)(), 0, []
        for _ in range(REPEAT):
            u.SendMessageW(main, 0x111, 4168, None)                  # EEID_TOP
            t = time.perf_counter()
            u.SendMessageW(main, 0x835, 0x21, mem)                   # EE_FINDW, next and quiet
            times.append(time.perf_counter() - t)
            u.SendMessageW(main, 0x806, 0, mem + 2048)               # EE_GET_CARET_POS
            k.ReadProcessMemory(pi.p, mem + 2048, pos, 16, None)
            hits += pos[1] > file.stat().st_size // 200              # near the last line
        u.PostMessageW(main, 0x10, None, None)
        k.WaitForSingleObject(pi.p, 4000)
        return hits, times
    finally:
        E.k.TerminateJobObject(job, 1)


def npp(ed, file, work, desk, dname):
    cmd, env = E.command(ed, E.EDITORS[ed][1], file, work / "profiles" / ed)
    job, _, _ = E.start(cmd, env, work, dname)
    try:
        main = wait(lambda: window(desk, file.name), 120, "window")
        settle(job)
        before = {h for h, _ in E.windows(desk)}
        u.PostMessageW(main, 0x111, 43001, None)                     # Search > Find...
        dlg = wait(lambda: next((h for h, _ in E.windows(desk) if h not in before), None), 20, "find dialog")
        combo = u.GetDlgItem(dlg, 1601)
        edit = u.FindWindowExW(combo, None, "Edit", None)
        text = C.create_unicode_buffer(E.NEEDLE)
        u.SendMessageW(edit, 0xC, None, C.addressof(text))
        sci = next(h for h in iter_children(main, "Scintilla") if u.IsWindowVisible(h))
        size, hits, times = file.stat().st_size, 0, []
        for _ in range(REPEAT):
            u.SendMessageW(sci, 2025, 0, None)                       # SCI_GOTOPOS
            t = time.perf_counter()
            u.SendMessageW(u.GetDlgItem(dlg, 1), 0xF5, None, None)   # click "Find Next"
            times.append(time.perf_counter() - t)
            hits += u.SendMessageW(sci, 2008, None, None) > size - 100   # SCI_GETCURRENTPOS
        return hits, times
    finally:
        E.k.TerminateJobObject(job, 1)


def iter_children(parent, cls):
    h = None
    while h := u.FindWindowExW(parent, h, cls, None):
        yield h


def vscode(ed, file, work, desk, dname):
    from websockets.sync.client import connect
    port = 9377
    cmd, env = E.command(ed, E.EDITORS[ed][1], file, work / "profiles" / ed)
    cmd += (f" --remote-debugging-port={port} --disable-renderer-backgrounding "
            "--disable-background-timer-throttling --disable-backgrounding-occluded-windows")
    job, _, _ = E.start(cmd, env, work, dname)
    try:
        wait(lambda: window(desk, file.name), 120, "window")
        settle(job)
        pages = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json"))
        url = next(p["webSocketDebuggerUrl"] for p in pages if p["type"] == "page")
        with connect(url, max_size=None, origin=None) as ws:
            n = 0

            def call(method, **params):
                nonlocal n
                n += 1
                ws.send(json.dumps({"id": n, "method": method, "params": params}))
                while True:
                    r = json.loads(ws.recv(timeout=120))
                    if r.get("id") == n:
                        return r.get("result", {})

            def js(expr):
                return call("Runtime.evaluate", expression=expr, returnByValue=True)["result"].get("value")

            def key(name, code, vk, mod=0):
                for t in ("rawKeyDown", "keyUp"):
                    call("Input.dispatchKeyEvent", type=t, key=name, code=code, windowsVirtualKeyCode=vk, modifiers=mod)

            count = "(document.querySelector('.find-widget .matchesCount')||{}).textContent||''"
            js("document.querySelector('.monaco-editor .native-edit-context, .monaco-editor textarea').focus()")
            hits, times = 0, []
            for _ in range(REPEAT):
                key("Escape", "Escape", 27)
                key("Home", "Home", 36, 2)
                key("f", "KeyF", 70, 2)
                key("a", "KeyA", 65, 2)
                key("Backspace", "Backspace", 8)
                wait(lambda: " 1" not in js(count), 60, "empty find box")
                time.sleep(0.6)
                t = time.perf_counter()
                call("Input.insertText", text=E.NEEDLE)
                wait(lambda: js(count).strip().endswith(" 1"), 120, "match count")
                times.append(time.perf_counter() - t)
                hits += 1
            return hits, times
    finally:
        E.k.TerminateJobObject(job, 1)


HOW = {"myedit": macro, "emeditor": emeditor, "npp": npp, "vscode": vscode}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", type=Path, required=True)
    ap.add_argument("--sizes", default="10MB,100MB,1GB")
    ap.add_argument("--editors", default="myedit,npp,emeditor,vscode")
    a = ap.parse_args()
    a.work.mkdir(parents=True, exist_ok=True)
    dname = f"myedit-search-{os.getpid()}"
    desk = u.CreateDesktopW(dname, None, None, 0, 0x10000000, None)
    u.SetThreadDesktop(desk)
    eds, rows = a.editors.split(","), []
    for s in a.sizes.split(","):
        f = a.work / f"bench-{s}.log"
        E.make(f, int(float(s[:-2]) * E.UNITS[s[-2:]]))
        with open(f, "rb") as h:
            while h.read(1 << 24):
                pass
        cells = []
        for ed in eds:
            try:
                E.idle()
                hits, times = HOW[ed](ed, f, a.work, desk, dname)
                ok = hits == REPEAT
                cells.append(f"{statistics.median(times):.3f} s" if ok else "-")
                print(f"{s:>6} {ed:9} hits {hits}/{REPEAT}  " + " ".join(f"{t:.3f}" for t in times), flush=True)
            except Exception as e:
                cells.append("-")
                print(f"{s:>6} {ed:9} {type(e).__name__}: {e} {[t for _, t in E.windows(desk)][:4]}", flush=True)
            time.sleep(0.5)
        rows.append(f"| {s} | " + " | ".join(cells) + " |")
    print("\n| File | " + " | ".join(E.EDITORS[e][0] for e in eds) + " |\n|---|" + "---:|" * len(eds))
    print("\n".join(rows))


if __name__ == "__main__":
    sys.exit(main())
