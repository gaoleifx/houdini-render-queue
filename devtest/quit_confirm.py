"""真窗口验证：退出确认只在「有任务正在执行」时弹。

流程：
  1. 空闲（队列里只有排队、没有执行中）→ WM_CLOSE 直接关闭，进程退出码 0，不弹确认框。
  2. 有任务正在执行 → WM_CLOSE 后进程存活（弹确认框）；点「取消」→ 原「退出程序」
     位置再点一下也不退出（确认框确实关了）。
  3. 新起一个执行中实例 → WM_CLOSE → 点「退出程序」→ 退出码 0。

「执行中」用假 hython（devtest/inst/22.0.429/bin/hython.bat）+ `--run` 造：
把快照库里的排队任务改成 5 帧、每帧睡 6 秒（HRQ_FAKE_FRAME_SEC），够整个用例跑完。
按钮坐标按快照里的物理客户区像素写死（本机 1939x975 窗口）；窗口尺寸/字号
变了需要按确认框快照重新量。
"""
import ctypes
import ctypes.wintypes as wt
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = os.path.join(ROOT, "target", "release", "houdini-render-queue.exe")
SRC_APPDATA = os.path.join(ROOT, "devtest", "snap-appdata", "HoudiniRenderQueue")
FAKE_HYTHON = os.path.join(ROOT, "devtest", "inst", "22.0.429", "bin", "hython.bat")
FAKE_HIP = os.path.join(ROOT, "devtest", "out", "e2e.hip")
FAKE_FRAME_SEC = "6"

# 快照里量出来的按钮中心（物理客户区像素）
BTN_CANCEL = (1006, 560)
BTN_QUIT = (1108, 560)

u32 = ctypes.windll.user32
k32 = ctypes.windll.kernel32
u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]
u32.ClientToScreen.argtypes = [wt.HWND, ctypes.POINTER(wt.POINT)]


def find_window(pid):
    """按客户区面积取最大，跳过 winit 的 0x0 影子窗口。"""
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
    u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, 0x0001 | 0x0004)
    return bool(u32.GetForegroundWindow() == hwnd or ok)


def click(hwnd, x, y):
    pt = wt.POINT(x, y)
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    u32.SetCursorPos(pt.x, pt.y)
    time.sleep(0.25)
    u32.mouse_event(0x0002, 0, 0, 0, 0)  # LEFTDOWN
    time.sleep(0.08)
    u32.mouse_event(0x0004, 0, 0, 0, 0)  # LEFTUP
    time.sleep(0.3)


def prep_appdata(running=False):
    """拷一份隔离 APPDATA；running=True 时把队列任务改造成慢速假渲染。"""
    tmp = tempfile.mkdtemp(prefix="hrq-quit-")
    appdata = os.path.join(tmp, "HoudiniRenderQueue")
    shutil.copytree(SRC_APPDATA, appdata)
    if running:
        db = os.path.join(appdata, "state.db")
        con = sqlite3.connect(db)
        con.execute(
            "UPDATE jobs SET hython=?, hip=?, node_path=?, category=?, output=?, "
            "fstart=1, fend=5, frames='1-5', status='queued', attempts=0",
            (FAKE_HYTHON, FAKE_HIP, "/out/geo_cache", "cache", "$HIP/geo/cache.$F4.bgeo.sc"),
        )
        con.commit()
        con.close()
    return tmp


def launch(appdata, extra=(), env_extra=None):
    env = dict(os.environ, APPDATA=appdata)
    if env_extra:
        env.update(env_extra)
    return subprocess.Popen([EXE, *extra], env=env)


def wait_window(proc):
    for _ in range(80):
        hwnd = find_window(proc.pid)
        if hwnd:
            return hwnd
        time.sleep(0.2)
    return None


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()


def phase_idle():
    """空闲：WM_CLOSE 直接关，不弹确认框。"""
    appdata = prep_appdata()
    proc = launch(appdata)
    try:
        hwnd = wait_window(proc)
        if not hwnd:
            print("没找到窗口")
            return False
        time.sleep(1.5)
        u32.PostMessageW(hwnd, 0x0010, 0, 0)  # WM_CLOSE
        for _ in range(25):
            if proc.poll() is not None:
                break
            time.sleep(0.2)
        code = proc.poll()
        print("空闲关窗退出码:", code, "（期望 0，不弹确认框）")
        return code == 0
    finally:
        stop(proc)
        shutil.rmtree(appdata, ignore_errors=True)


def start_running():
    """起一个真有任务在执行中的实例，返回 (proc, hwnd, appdata)。"""
    appdata = prep_appdata(running=True)
    proc = launch(
        appdata,
        extra=("--run",),
        env_extra={"HRQ_FAKE_FRAME_SEC": FAKE_FRAME_SEC},
    )
    hwnd = wait_window(proc)
    if not hwnd:
        stop(proc)
        shutil.rmtree(appdata, ignore_errors=True)
        return proc, None, appdata
    # 等引擎把第一块任务派下去（窗口出来后约 1~2 秒进入执行中）
    time.sleep(3.0)
    return proc, hwnd, appdata


def prepare_click(hwnd):
    u32.SetWindowPos(hwnd, 0, 0, 0, 0, 0, 0x0001 | 0x0004)
    time.sleep(0.3)
    if not force_foreground(hwnd):
        print("抢前台失败")
        return False
    time.sleep(0.3)
    return True


def phase_cancel():
    proc, hwnd, appdata = start_running()
    try:
        if not hwnd or not prepare_click(hwnd):
            return False
        u32.PostMessageW(hwnd, 0x0010, 0, 0)
        time.sleep(1.0)
        alive = proc.poll() is None
        print("执行中 WM_CLOSE 后存活:", alive)
        if not alive:
            return False
        click(hwnd, *BTN_CANCEL)
        time.sleep(0.6)
        # 确认框已关：原「退出程序」位置现在落在主界面上，不能把程序关掉
        click(hwnd, *BTN_QUIT)
        time.sleep(0.6)
        still = proc.poll() is None
        print("点取消后再点原确认位置仍存活:", still)
        return still
    finally:
        stop(proc)
        shutil.rmtree(appdata, ignore_errors=True)


def phase_confirm():
    proc, hwnd, appdata = start_running()
    try:
        if not hwnd or not prepare_click(hwnd):
            return False
        u32.PostMessageW(hwnd, 0x0010, 0, 0)
        time.sleep(1.0)
        # 首次点击偶尔会被 Windows 拿去激活窗口：没退出就再点一次（最多 3 次）
        for _ in range(3):
            click(hwnd, *BTN_QUIT)
            for _ in range(15):
                if proc.poll() is not None:
                    break
                time.sleep(0.2)
            if proc.poll() is not None:
                break
        code = proc.wait(timeout=5) if proc.poll() is not None else None
        print("点「退出程序」后退出码:", code)
        return code == 0
    finally:
        stop(proc)
        shutil.rmtree(appdata, ignore_errors=True)


def main():
    ok = phase_idle() and phase_cancel() and phase_confirm()
    print("结果:", "通过" if ok else "失败")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
