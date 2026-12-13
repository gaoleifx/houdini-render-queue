"""真窗口验证：执行区（QUEUE）卡片的拖动排序。

用法: python devtest/drag_queue.py <from_y> <to_y> [out.bmp]

按下点固定在 x 上（卡片标题文字上，避开 ▲▼× 那几个按钮），从 from_y 分小步移到
to_y 再松手。坐标是**物理**客户区像素（快照 bmp 的坐标就是它，本机 DPI 148%）。
"""
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
APPDATA = os.environ.get("HRQ_TEST_APPDATA") or os.path.join(ROOT, "devtest", "task-drag-appdata")
X = int(os.environ.get("HRQ_DRAG_X") or 1620)
# 窗口落点：默认左上角；本机副屏是 2560..5120，用 HRQ_WIN_X=2700 挪过去，别抢主屏
WIN_X = int(os.environ.get("HRQ_WIN_X") or 0)
WIN_Y = int(os.environ.get("HRQ_WIN_Y") or 0)

u32 = ctypes.windll.user32
k32 = ctypes.windll.kernel32
SWP_NOSIZE = 0x0001
SWP_NOZORDER = 0x0004
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]


def force_foreground(hwnd):
    """把窗口硬顶到最前。

    后台进程直接 SetForegroundWindow 常被 Windows 拒（返回 False），窗口还压在
    终端下面 —— 后面的按下就全落到终端上了，看着像「按钮没接上」。
    走 AttachThreadInput 把前台线程的输入队列接过来才稳。
    """
    u32.ShowWindow(hwnd, 9)  # SW_RESTORE
    u32.SetWindowPos(hwnd, -1, 0, 0, 0, 0, 0x0001 | 0x0002)  # HWND_TOPMOST + SHOW
    fg = u32.GetForegroundWindow()
    tid_fg = u32.GetWindowThreadProcessId(fg, None)
    tid_me = k32.GetCurrentThreadId()
    u32.AttachThreadInput(tid_me, tid_fg, True)
    u32.BringWindowToTop(hwnd)
    ok = u32.SetForegroundWindow(hwnd)
    u32.AttachThreadInput(tid_me, tid_fg, False)
    u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER)  # 取消置顶
    return bool(u32.GetForegroundWindow() == hwnd or ok)


def find_window(pid):
    """挑主窗口：按客户区面积取最大（进程里还有 winit 的 0x0 影子窗口）。"""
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
    pt = wt.POINT(x, y)
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    return pt


def main():
    from_y = int(sys.argv[1]) if len(sys.argv) > 1 else 156
    to_y = int(sys.argv[2]) if len(sys.argv) > 2 else 285
    out = sys.argv[3] if len(sys.argv) > 3 else os.path.join(ROOT, "devtest", "out", "drag_queue.bmp")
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
        for _ in range(80):
            r = wt.RECT()
            u32.GetClientRect(hwnd, ctypes.byref(r))
            if r.right - r.left > 800:
                break
            time.sleep(0.25)
        time.sleep(1.5)
        # 窗口每次启动会往右下错开，不复位就会点空
        u32.SetWindowPos(hwnd, 0, WIN_X, WIN_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
        time.sleep(0.4)
        print("foreground ok:", force_foreground(hwnd))
        time.sleep(0.4)

        # 先点一下这张卡（激活窗口），再按住拖：第一次按下常被 Windows 拿去激活窗口
        p = screen_pt(hwnd, X, from_y)
        u32.SetCursorPos(p.x, p.y)
        time.sleep(0.3)
        u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.1)
        u32.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.5)

        p = screen_pt(hwnd, X, from_y)
        u32.SetCursorPos(p.x, p.y)
        time.sleep(0.3)
        u32.mouse_event(0x0002, 0, 0, 0, 0)  # 左键按下
        time.sleep(0.3)
        step = 6 if to_y > from_y else -6
        y = from_y
        while (to_y - y) * step > 0:
            y += step
            p2 = screen_pt(hwnd, X, y)
            u32.SetCursorPos(p2.x, p2.y)
            time.sleep(0.04)
        time.sleep(0.5)
        # HRQ_HOLD_SEC>0：按住不放等快照，用来截「正在被拖」的抬起样式
        hold = float(os.environ.get("HRQ_HOLD_SEC") or 0)
        if hold > 0:
            time.sleep(hold)
        u32.mouse_event(0x0004, 0, 0, 0, 0)  # 松开
        print(f"拖完: {from_y} -> {to_y}")
        # 松手后等一次同步落库（本地是 SetJobs → 引擎写 ord），否则 terminate 会截断
        time.sleep(1.5)
        for _ in range(120):
            if os.path.exists(out):
                break
            time.sleep(0.25)
        print("snapshot:", os.path.exists(out))
    finally:
        proc.terminate()
        time.sleep(0.8)
    return 0


if __name__ == "__main__":
    sys.exit(main())
