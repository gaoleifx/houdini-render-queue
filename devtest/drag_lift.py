"""真窗口验证：拖动过程中的「抬起」样式。

用法: python devtest/drag_lift.py <from_y> <to_y> [out.bmp]

和 drag_project.py 的差别只有一处：拖到目标位置后**不松手**，等程序自己按
--snapshot-delay 落盘。这样截到的是「正在拖动」那一帧，能看清抬起样式在真实
手势里成不成立（描边有没有被裁、阴影盖没盖住上一行）。
"""
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

os.environ.setdefault(
    "HRQ_TEST_APPDATA",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "snap-appdata"),
)
import drag_project as dp  # noqa: E402  复用找窗口 / 复位 / 分步移动那套

ROOT = dp.ROOT


def main():
    from_y = int(sys.argv[1]) if len(sys.argv) > 1 else 135
    to_y = int(sys.argv[2]) if len(sys.argv) > 2 else 200
    out = sys.argv[3] if len(sys.argv) > 3 else os.path.join(ROOT, "devtest", "out", "drag_lift.bmp")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if os.path.exists(out):
        os.remove(out)

    # 拖动大约在第 4~5 秒完成，快照放在 9 秒：那时候键还按着
    proc = subprocess.Popen(
        [dp.EXE, "--snapshot", out, "--snapshot-delay", "9000"],
        env=dict(os.environ, APPDATA=dp.APPDATA),
    )
    try:
        hwnd = None
        for _ in range(80):
            hwnd = dp.find_window(proc.pid)
            if hwnd:
                break
            time.sleep(0.2)
        if not hwnd:
            print("没找到窗口")
            return 1
        for _ in range(80):
            r = wt.RECT()
            dp.u32.GetClientRect(hwnd, ctypes.byref(r))
            if r.right - r.left > 800:
                break
            time.sleep(0.25)
        time.sleep(1.2)
        dp.u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, dp.SWP_NOSIZE | dp.SWP_NOZORDER)
        time.sleep(0.4)
        dp.u32.SetForegroundWindow(hwnd)
        time.sleep(0.3)

        # 先点一下（激活窗口 + 选中），第一次按下可能被 Windows 拿去激活窗口
        pt = wt.POINT(170, from_y)
        dp.u32.ClientToScreen(hwnd, ctypes.byref(pt))
        dp.u32.SetCursorPos(pt.x, pt.y)
        time.sleep(0.3)
        dp.u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.1)
        dp.u32.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.5)

        pt = wt.POINT(170, from_y)
        dp.u32.ClientToScreen(hwnd, ctypes.byref(pt))
        dp.u32.SetCursorPos(pt.x, pt.y)
        time.sleep(0.3)
        dp.u32.mouse_event(0x0002, 0, 0, 0, 0)
        time.sleep(0.25)
        step = 6 if to_y > from_y else -6
        y = from_y
        while (to_y - y) * step > 0:
            y += step
            p2 = wt.POINT(170, y)
            dp.u32.ClientToScreen(hwnd, ctypes.byref(p2))
            dp.u32.SetCursorPos(p2.x, p2.y)
            time.sleep(0.03)
        print(f"到位 {from_y} -> {to_y}，保持按住等快照")
        for _ in range(160):
            if os.path.exists(out):
                break
            time.sleep(0.25)
        print("snapshot:", os.path.exists(out))
        dp.u32.mouse_event(0x0004, 0, 0, 0, 0)
        time.sleep(0.6)
    finally:
        proc.terminate()
        time.sleep(0.6)
    return 0


if __name__ == "__main__":
    sys.exit(main())
