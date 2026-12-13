"""真窗口验证：左栏工程卡片的拖动排序。

用法: python devtest/drag_project.py <from_y> <to_y> [out.bmp]

按下点固定在左栏卡片内容区中线（x=170），从 from_y 分多步移到 to_y 再松手。
一路小步移动是必须的：Slint 的 hover/拖动都靠鼠标移动事件驱动，
一次跳到目标位置只会产生一个 move 事件，虽然也能触发，但不是一个真实用户的手势。
"""
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
APPDATA = os.environ.get("HRQ_TEST_APPDATA") or os.path.join(ROOT, "devtest", "drag-appdata")

u32 = ctypes.windll.user32
SWP_NOSIZE = 0x0001
SWP_NOZORDER = 0x0004
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]


def find_window(pid):
    """挑主窗口：按客户区面积取最大。

    进程里还有 winit 的 "Winit Thread Event Target"（可见但 0x0），
    拿它算 ClientToScreen 会把点击落到别处，起初排查了很久。
    """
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


def click(x, y):
    pt = wt.POINT(x, y)
    u32.SetCursorPos(pt.x - 40, pt.y)
    time.sleep(0.2)
    u32.SetCursorPos(pt.x, pt.y)
    time.sleep(0.3)
    u32.mouse_event(0x0002, 0, 0, 0, 0)
    time.sleep(0.1)
    u32.mouse_event(0x0004, 0, 0, 0, 0)


def main():
    from_y = int(sys.argv[1]) if len(sys.argv) > 1 else 135
    to_y = int(sys.argv[2]) if len(sys.argv) > 2 else 245
    out = sys.argv[3] if len(sys.argv) > 3 else os.path.join(ROOT, "devtest", "out", "drag.bmp")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if os.path.exists(out):
        os.remove(out)

    proc = subprocess.Popen(
        [EXE, "--snapshot", out, "--snapshot-delay",
         os.environ.get("HRQ_SNAP_DELAY") or "15000"],
        env=dict(os.environ, APPDATA=APPDATA),
    )
    try:
        hwnd = None
        for _ in range(80):
            hwnd = find_window(proc.pid)
            if hwnd:
                break
            time.sleep(0.2)
        if not hwnd:
            print("没找到窗口")
            return 1
        # 等界面真正布局出来再动手：工程多的时候启动要read每个 hip 的版本头，
        # 2 秒内窗口可能还是 0x0，这时候按下去哪儿都不是
        for _ in range(80):
            r = wt.RECT()
            u32.GetClientRect(hwnd, ctypes.byref(r))
            if r.right - r.left > 800:
                break
            time.sleep(0.25)
        time.sleep(1.2)
        # 窗口每次启动会往右下错开，不复位就会点空（这一坑很隐蔽）
        u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
        time.sleep(0.4)
        u32.SetForegroundWindow(hwnd)
        time.sleep(0.3)
        print("foreground ok:", u32.GetForegroundWindow() == hwnd)

        # 先点一下这张卡（激活窗口 + 选中），再按住拖。
        # 不先点的话第一次按下可能被 Windows 拿去激活窗口，卡片收不到 press。
        pt = wt.POINT(170, from_y)
        u32.ClientToScreen(hwnd, ctypes.byref(pt))
        u32.SetCursorPos(pt.x, pt.y)
        time.sleep(0.3)
        u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.1)
        u32.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.5)

        pt = wt.POINT(170, from_y)
        u32.ClientToScreen(hwnd, ctypes.byref(pt))
        u32.SetCursorPos(pt.x, pt.y)
        time.sleep(0.3)
        u32.mouse_event(0x0002, 0, 0, 0, 0)  # 左键按下
        time.sleep(0.25)
        # 分小步移动：每步 6px，等界面重排后再继续
        step = 6 if to_y > from_y else -6
        y = from_y
        while (to_y - y) * step > 0:
            y += step
            p2 = wt.POINT(170, y)
            u32.ClientToScreen(hwnd, ctypes.byref(p2))
            u32.SetCursorPos(p2.x, p2.y)
            time.sleep(0.03)
        time.sleep(0.3)
        u32.mouse_event(0x0004, 0, 0, 0, 0)  # 松开
        print(f"拖完: {from_y} -> {to_y}")
        # 等快照落盘
        for _ in range(120):
            if os.path.exists(out):
                break
            time.sleep(0.25)
        print("snapshot:", os.path.exists(out))
    finally:
        proc.terminate()
        time.sleep(0.6)
    return 0


if __name__ == "__main__":
    sys.exit(main())
