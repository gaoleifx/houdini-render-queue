"""点左栏工程卡片的上边缘，验证底部状态栏 HIP 是否跟着切换。

用法: python devtest/click_shot.py <x> <y> [<x> <y> ...]
APPDATA 用 devtest/snap-appdata（有真数据，不污染真实配置）。
"""
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
OUT = os.path.join(ROOT, "devtest", "out", "clickshot.bmp")
APPDATA = os.path.join(ROOT, "devtest", "snap-appdata")

u32 = ctypes.windll.user32
u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
u32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
u32.ClientToScreen.argtypes = [wt.HWND, ctypes.POINTER(wt.POINT)]
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]


def find_window(pid):
    found = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def cb(hwnd, _):
        p = wt.DWORD()
        u32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        if p.value == pid and u32.IsWindowVisible(hwnd):
            r = wt.RECT()
            u32.GetClientRect(hwnd, ctypes.byref(r))
            if r.right - r.left > 200:
                found.append(hwnd)
        return True

    u32.EnumWindows(cb, 0)
    return found[0] if found else None


def click(hwnd, x, y):
    pt = wt.POINT(x, y)
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    u32.SetCursorPos(pt.x, pt.y)
    time.sleep(0.12)
    u32.mouse_event(0x0002, 0, 0, 0, 0)
    time.sleep(0.06)
    u32.mouse_event(0x0004, 0, 0, 0, 0)


def main():
    plan = []
    for token in " ".join(sys.argv[1:]).split():
        xs, ys = token.split(",")
        plan.append((int(xs), int(ys)))
    env = dict(os.environ, APPDATA=APPDATA)
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    if os.path.exists(OUT):
        os.remove(OUT)
    proc = subprocess.Popen([EXE, "--snapshot", OUT, "--snapshot-delay", "9000"], env=env)
    try:
        hwnd = None
        for _ in range(60):
            hwnd = find_window(proc.pid)
            if hwnd:
                break
            time.sleep(0.2)
        if not hwnd:
            print("没找到窗口")
            return 1
        time.sleep(2.5)
        for i, (cx, cy) in enumerate(plan):
            click(hwnd, cx, cy)
            print(f"第 {i + 1} 次点击 ({cx},{cy})")
            time.sleep(0.9)
        time.sleep(8.0)
        print("快照存在:", os.path.exists(OUT))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    return 0


if __name__ == "__main__":
    sys.exit(main())
