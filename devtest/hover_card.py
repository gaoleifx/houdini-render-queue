"""悬停左栏工程卡片，让上移/下移箭头显形后截图。

用法: python devtest/hover_card.py <x> <y> <out.bmp>
坐标是窗口客户区像素（未缩放），APPDATA 用 devtest/snap-appdata。
"""
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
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


def main():
    x, y = int(sys.argv[1]), int(sys.argv[2])
    out = sys.argv[3]
    env = dict(os.environ, APPDATA=APPDATA)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if os.path.exists(out):
        os.remove(out)
    proc = subprocess.Popen(
        [EXE, "--snapshot", out, "--snapshot-delay", "9000"], env=env
    )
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
        time.sleep(2.0)
        u32.SetForegroundWindow(hwnd)
        time.sleep(0.3)
        pt = wt.POINT(x, y)
        u32.ClientToScreen(hwnd, ctypes.byref(pt))
        # 先移到旁边再挪进来，确保产生 WM_MOUSEMOVE（Slint 靠它更新 hover）
        u32.SetCursorPos(pt.x - 40, pt.y)
        time.sleep(0.2)
        for _ in range(3):
            u32.SetCursorPos(pt.x + (1 if _ % 2 else -1), pt.y + (1 if _ % 2 else -1))
            time.sleep(0.15)
        u32.SetCursorPos(pt.x, pt.y)
        print(f"悬停客户区 ({x},{y}) -> 屏幕 ({pt.x},{pt.y})；窗口矩形:")
        r = wt.RECT()
        u32.GetClientRect(hwnd, ctypes.byref(r))
        print(f"  client {r.left},{r.top}..{r.right},{r.bottom}")
        time.sleep(7.0)
        print("快照存在:", os.path.exists(out))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    return 0


if __name__ == "__main__":
    sys.exit(main())
