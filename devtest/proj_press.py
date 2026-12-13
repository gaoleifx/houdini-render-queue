"""真窗口验证：按住左栏工程卡不放，卡片不应该「抬起」。

用法: python devtest/proj_press.py <y> [<move_px>] [out.bmp]

`move_px` 是按住之后分小步移动的纵向像素：
  - 0 / 3 → 没越过起拖阈值，卡片应保持原样（内容还在、没有幽灵卡）
  - 30    → 越过阈值，卡片抬起（原位变空壳 + 跟着指针的幽灵卡）

截图在按住期间拍（`--snapshot-delay` 到点自动落盘），所以看到的就是「按下那一刻」。
窗口丢副屏（本机主屏 0..2560、副屏 2560..5120），不抢主屏前台。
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
WIN_X = int(os.environ.get("HRQ_WIN_X") or 2700)
WIN_Y = int(os.environ.get("HRQ_WIN_Y") or 80)

u32 = ctypes.windll.user32
k32 = ctypes.windll.kernel32
SWP_NOSIZE = 0x0001
SWP_NOZORDER = 0x0004
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]


def force_foreground(hwnd):
    """把窗口硬顶到最前：后台进程只 SetForegroundWindow 常被拒（返回 False），
    窗口还压在终端下面，后面的按下就全落到终端上了。"""
    u32.ShowWindow(hwnd, 9)  # SW_RESTORE
    u32.SetWindowPos(hwnd, -1, WIN_X, WIN_Y, 0, 0, SWP_NOSIZE | 0x0002)  # TOPMOST + SHOW
    fg = u32.GetForegroundWindow()
    tid_fg = u32.GetWindowThreadProcessId(fg, None)
    tid_me = k32.GetCurrentThreadId()
    u32.AttachThreadInput(tid_me, tid_fg, True)
    u32.BringWindowToTop(hwnd)
    ok = u32.SetForegroundWindow(hwnd)
    u32.AttachThreadInput(tid_me, tid_fg, False)
    u32.SetWindowPos(hwnd, 0, WIN_X, WIN_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER)  # 取消置顶
    return bool(u32.GetForegroundWindow() == hwnd or ok)


def find_window(pid):
    """挑主窗口：按客户区面积取最大（进程里还有 winit 的 0x0 隐藏窗口）。"""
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


def to_screen(hwnd, x, y):
    pt = wt.POINT(x, y)
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    return pt.x, pt.y


def main():
    press_y = int(sys.argv[1]) if len(sys.argv) > 1 else 135
    move_px = int(sys.argv[2]) if len(sys.argv) > 2 else 0
    out = sys.argv[3] if len(sys.argv) > 3 else os.path.join(
        ROOT, "devtest", "out", f"press_{move_px}.bmp")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if os.path.exists(out):
        os.remove(out)

    delay = os.environ.get("HRQ_SNAP_DELAY") or "20000"
    log_path = os.path.join(ROOT, "devtest", "out", "proj_press.log")
    log = open(log_path, "wb")
    proc = subprocess.Popen(
        [EXE, "--snapshot", out, "--snapshot-delay", delay],
        env=dict(os.environ, APPDATA=APPDATA),
        stdout=log,
        stderr=log,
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
        # 窗口每次启动往右下错开，先钉到副屏固定位置再算坐标
        u32.SetWindowPos(hwnd, 0, WIN_X, WIN_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER)
        time.sleep(0.4)
        print("foreground ok:", force_foreground(hwnd))
        time.sleep(1.0)

        # 先点一下这张卡：激活窗口 + 让 Slint 有 hover，第一次按下才不会被系统吃掉
        sx, sy = to_screen(hwnd, 170, press_y)
        u32.SetCursorPos(sx, sy)
        time.sleep(0.3)
        u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.1)
        u32.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.5)

        # 真正按下，之后不动（或只动几像素）
        u32.SetCursorPos(sx, sy)
        time.sleep(0.3)
        print("目标窗口:", hwnd, "实际命中:", u32.WindowFromPoint(wt.POINT(sx, sy)), "屏幕坐标:", (sx, sy))
        u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.3)
        if move_px:
            step = 2 if move_px > 0 else -2
            y = press_y
            target = press_y + move_px
            while (target - y) * step > 0:
                y += step
                px, py = to_screen(hwnd, 170, y)
                u32.SetCursorPos(px, py)
                time.sleep(0.08)
        print(f"按住 ({170},{press_y}) 移动 {move_px}px，等快照…")

        # 保持按住，等 --snapshot-delay 到点把画面拍下来
        for _ in range(int(delay) // 250 + 40):
            if os.path.exists(out) and os.path.getsize(out) > 0:
                break
            time.sleep(0.25)
        time.sleep(0.3)
        u32.mouse_event(0x0004, 0, 0, 0, 0)
        print("snapshot:", os.path.exists(out))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        log.close()
        try:
            print("---- 子进程输出 ----")
            print(open(log_path, "rb").read().decode("utf-8", "replace")[-4000:])
        except OSError:
            pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
