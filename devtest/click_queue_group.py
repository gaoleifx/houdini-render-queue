"""点执行区头部的「分组」按钮，验证开关真的切换并落库。

用法: python devtest/click_queue_group.py <x> <y>
坐标是窗口客户区像素（未缩放），APPDATA 用 devtest/tag-appdata。
点完读 meta.queue_group，确认写进去了（按钮回调有没有接上，看这个最直接）。
"""
import ctypes
import ctypes.wintypes as wt
import os
import sqlite3
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
APPDATA = os.path.join(ROOT, "devtest", "tag-appdata")
DB = os.path.join(APPDATA, "HoudiniRenderQueue", "state.db")

u32 = ctypes.windll.user32
u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
u32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
u32.ClientToScreen.argtypes = [wt.HWND, ctypes.POINTER(wt.POINT)]
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]
u32.SetWindowPos.argtypes = [
    wt.HWND,
    wt.HWND,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_uint,
]
SWP_NOSIZE = 0x0001
SWP_NOZORDER = 0x0004

MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004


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


def meta_flag():
    c = sqlite3.connect(DB, timeout=3)
    try:
        row = c.execute("select v from meta where k='queue_group'").fetchone()
        return row[0] if row else None
    finally:
        c.close()


def main():
    x, y = int(sys.argv[1]), int(sys.argv[2])
    print("点击前 queue_group =", meta_flag())
    env = dict(os.environ, APPDATA=APPDATA)
    proc = subprocess.Popen([EXE], env=env)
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
        # 窗口位置会随每次启动往右下错开（上次关掉时记的位置），跑几次就出屏了，
        # 点击会落到屏幕外。先挪到固定位置再点，坐标才有意义。
        u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
        time.sleep(0.3)
        u32.SetForegroundWindow(hwnd)
        time.sleep(0.3)
        pt = wt.POINT(x, y)
        u32.ClientToScreen(hwnd, ctypes.byref(pt))
        # 先挪进来产生 hover，再按下抬起：Slint 的 Clicked 需要 down+up 落在同一控件
        u32.SetCursorPos(pt.x - 30, pt.y)
        time.sleep(0.2)
        u32.SetCursorPos(pt.x, pt.y)
        time.sleep(0.4)
        u32.mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0)
        time.sleep(0.08)
        u32.mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0)
        print(f"点击客户区 ({x},{y}) -> 屏幕 ({pt.x},{pt.y})")
        time.sleep(1.5)
        print("点击后 queue_group =", meta_flag())
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    return 0


if __name__ == "__main__":
    sys.exit(main())
