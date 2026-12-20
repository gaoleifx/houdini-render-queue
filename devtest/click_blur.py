"""真窗口验证：帧范围输入框点到框外（空白 / 标题栏）会主动失焦并提交。

用法: python devtest/click_blur.py

坐标是**物理**客户区像素（快照/本机 148% DPI 下 1939x975 的界面）。
每个用例都会重置 APPDATA 副本，避免互相污染。
"""
import ctypes
import ctypes.wintypes as wt
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
SRC_APPDATA = os.path.join(ROOT, "devtest", "snap-appdata")
TEST_APPDATA = os.path.join(ROOT, "devtest", "blur-appdata")
DB_PATH = os.path.join(TEST_APPDATA, "HoudiniRenderQueue", "state.db")
WIN_X = int(os.environ.get("HRQ_WIN_X") or 2700)
WIN_Y = int(os.environ.get("HRQ_WIN_Y") or 80)

# 节点表第一/二/三行的帧范围输入框中心（物理像素，客户区坐标）
FIELDS = [(895, 214), (895, 246), (895, 276)]
# 右侧日志区的空白位置
BLANK = (1700, 760)

u32 = ctypes.windll.user32
k32 = ctypes.windll.kernel32
SWP_NOSIZE = 0x0001
SWP_NOZORDER = 0x0004
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]


def force_foreground(hwnd):
    u32.ShowWindow(hwnd, 9)
    u32.SetWindowPos(hwnd, -1, 0, 0, 0, 0, 0x0001 | 0x0002)
    fg = u32.GetForegroundWindow()
    tid_fg = u32.GetWindowThreadProcessId(fg, None)
    tid_me = k32.GetCurrentThreadId()
    u32.AttachThreadInput(tid_me, tid_fg, True)
    u32.BringWindowToTop(hwnd)
    ok = u32.SetForegroundWindow(hwnd)
    u32.AttachThreadInput(tid_me, tid_fg, False)
    u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
    return bool(u32.GetForegroundWindow() == hwnd or ok)


def find_window(pid):
    found = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def cb(hwnd, _):
        p = wt.DWORD()
        u32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        if p.value == pid and u32.IsWindowVisible(hwnd):
            r = wt.RECT()
            u32.GetClientRect(hwnd, ctypes.byref(r))
            area = (r.right - r.left) * (r.bottom - r.top)
            if area > 0:
                found.append((area, hwnd))
        return True

    u32.EnumWindows(cb, 0)
    found.sort(reverse=True)
    return found[0][1] if found else None


def screen_pt(hwnd, x, y):
    pt = wt.POINT(int(x), int(y))
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    return pt.x, pt.y


def click(hwnd, x, y):
    sx, sy = screen_pt(hwnd, x, y)
    u32.SetCursorPos(sx, sy)
    time.sleep(0.15)
    u32.mouse_event(0x0002, 0, 0, 0, 0)
    time.sleep(0.06)
    u32.mouse_event(0x0004, 0, 0, 0, 0)
    time.sleep(0.35)


def key(vk, up=False):
    u32.keybd_event(vk, 0, 2 if up else 0, 0)


def tap(vk):
    key(vk)
    time.sleep(0.08)
    key(vk, True)
    time.sleep(0.08)


def type_range(text):
    # Ctrl+A（按下/抬起之间留足时间，避免 Slint 漏掉组合键导致原文本没被替换）
    key(0x11)
    time.sleep(0.12)
    tap(0x41)
    time.sleep(0.12)
    key(0x11, True)
    time.sleep(0.25)
    for ch in text:
        vk = 0xBD if ch == "-" else ord(ch)
        tap(vk)
    time.sleep(0.35)


def read_ranges():
    try:
        c = sqlite3.connect(DB_PATH, timeout=2)
        row = c.execute("select v from meta where k='ranges'").fetchone()
        c.close()
        return json.loads(row[0]) if row and row[0] else {}
    except Exception:
        return {}


def wait_ranges(contains, timeout=2.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        r = read_ranges()
        if contains(r):
            return r
        time.sleep(0.1)
    return read_ranges()


def run_case(name, field_idx, text, click_pos, target_has, expect_commit=True):
    if os.path.exists(TEST_APPDATA):
        shutil.rmtree(TEST_APPDATA)
    shutil.copytree(SRC_APPDATA, TEST_APPDATA)
    proc = subprocess.Popen([EXE], env=dict(os.environ, APPDATA=TEST_APPDATA))
    try:
        hwnd = None
        for _ in range(100):
            hwnd = find_window(proc.pid)
            if hwnd:
                break
            time.sleep(0.2)
        if not hwnd:
            print(f"[{name}] 没找到窗口")
            return False
        for _ in range(80):
            r = wt.RECT()
            u32.GetClientRect(hwnd, ctypes.byref(r))
            if r.right - r.left > 800:
                break
            time.sleep(0.25)
        time.sleep(1.2)
        u32.SetWindowPos(hwnd, 0, WIN_X, WIN_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
        time.sleep(0.3)
        if not force_foreground(hwnd):
            print(f"[{name}] 无法置前")
            return False
        time.sleep(0.4)

        # 先激活一下窗口，再点输入框
        click(hwnd, *BLANK)
        fx, fy = FIELDS[field_idx]
        click(hwnd, fx, fy)
        type_range(text)
        click(hwnd, *click_pos)
        if expect_commit:
            after = wait_ranges(target_has)
            ok = target_has(after)
        else:
            time.sleep(0.8)
            after = read_ranges()
            ok = not target_has(after)
        sample = {k.split("::")[-1]: v for k, v in after.items()}
        print(f"[{name}] {'PASS' if ok else 'FAIL'} after={sample}")
        return ok
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
        time.sleep(0.3)


def value_is(row_no, value):
    suffix = f"filecache{row_no}@A"

    def check(ranges):
        return any(k.endswith(suffix) and v == value for k, v in ranges.items())

    return check


def main():
    results = []

    # A. 点空白处提交 row1
    results.append(run_case("blank", 0, "1001-1005", BLANK, value_is(1, "1001-1005")))

    # B. 点输入框内部不提交（保留草稿）
    results.append(run_case("inside", 1, "1002-1006", FIELDS[1], value_is(2, "1002-1006"), expect_commit=False))

    # C. 点标题栏（非客户区）也提交 row3（x 必须落在窗口宽度内，取-30 会点到窗外）
    results.append(run_case("titlebar", 2, "1003-1007", (500, -12), value_is(3, "1003-1007")))

    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
