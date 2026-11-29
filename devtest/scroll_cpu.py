"""给运行中的实例发滚轮事件，并统计它在这段时间里吃掉的 CPU。

用法: python devtest/scroll_cpu.py <pid> [秒数]
鼠标先移到节点表中部，然后连续滚轮向下（每 40ms 一格），模拟真实的列表滚动。
"""
import ctypes
import ctypes.wintypes as wt
import sys
import time

u32 = ctypes.windll.user32
k32 = ctypes.windll.kernel32

u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
u32.ClientToScreen.argtypes = [wt.HWND, ctypes.POINTER(wt.POINT)]
u32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000


def find_window(pid):
    found = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def cb(hwnd, _):
        p = wt.DWORD()
        u32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        if p.value == pid and u32.IsWindowVisible(hwnd):
            found.append(hwnd)
        return True

    u32.EnumWindows(cb, 0)
    return found[0] if found else None


def cpu_ms(pid):
    h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        raise SystemExit(f"打不开进程 {pid}")
    creation, exit_, kernel, user = (wt.FILETIME() for _ in range(4))
    k32.GetProcessTimes(h, ctypes.byref(creation), ctypes.byref(exit_),
                        ctypes.byref(kernel), ctypes.byref(user))
    k32.CloseHandle(h)
    to_ms = lambda ft: (ft.dwHighDateTime << 32 | ft.dwLowDateTime) / 10000.0
    return to_ms(kernel) + to_ms(user)


def main():
    pid = int(sys.argv[1])
    secs = float(sys.argv[2]) if len(sys.argv) > 2 else 4.0
    hwnd = find_window(pid)
    if not hwnd:
        raise SystemExit("没找到窗口")
    pt = wt.POINT(700, 400)  # 节点表区域（客户区坐标）
    u32.ClientToScreen(hwnd, ctypes.byref(pt))
    u32.SetCursorPos(pt.x, pt.y)
    time.sleep(0.3)

    t0 = cpu_ms(pid)
    wall0 = time.time()
    steps = int(secs / 0.04)
    for _ in range(steps):
        u32.mouse_event(0x0800, 0, 0, -120, 0)  # MOUSEEVENTF_WHEEL，向下滚
        time.sleep(0.04)
    wall = time.time() - wall0
    busy = (cpu_ms(pid) - t0) / 1000.0
    print(f"滚动 {wall:.1f}s（{steps} 格）占用 CPU {busy:.2f}s → 平均 {busy / wall * 100:.0f}% 单核")


if __name__ == "__main__":
    main()
