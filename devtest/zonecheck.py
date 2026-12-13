"""用 IInternetSecurityManager::MapUrlToZone 查某个路径属于 IE 安全区域几。

区域号: 0=本机  1=本地 Intranet  2=可信站点  3=Internet  4=受限站点
启动 exe 时弹「打开文件 - 安全警告」，说明该路径被判成了 3(Internet) 或 4。
"""
import sys
import ctypes
from ctypes import c_void_p, c_wchar_p, c_uint32, POINTER, byref, WINFUNCTYPE

ZONE_NAMES = {0: "本机", 1: "本地 Intranet", 2: "可信站点", 3: "Internet", 4: "受限站点"}

urlmon = ctypes.WinDLL("urlmon")
ole32 = ctypes.WinDLL("ole32")
ole32.CoInitialize(None)

urlmon.CoInternetCreateSecurityManager.argtypes = [c_void_p, POINTER(c_void_p), c_uint32]
urlmon.CoInternetCreateSecurityManager.restype = ctypes.c_long

pp = c_void_p()
hr = urlmon.CoInternetCreateSecurityManager(None, byref(pp), 0)
if hr != 0 or not pp:
    print("CoInternetCreateSecurityManager failed: 0x%08X" % (hr & 0xFFFFFFFF))
    sys.exit(1)

_vtbl_addr = ctypes.cast(pp, POINTER(c_void_p))[0]
if __debug__:
    print("interface=0x%X vtable=0x%X" % (pp.value, _vtbl_addr))
funcs = ctypes.cast(c_void_p(_vtbl_addr), POINTER(c_void_p))
# vtable: 0 QueryInterface 1 AddRef 2 Release 3 SetSecuritySite 4 GetSecuritySite 5 MapUrlToZone
MapUrlToZone = WINFUNCTYPE(ctypes.c_long, c_void_p, c_wchar_p,
                           POINTER(c_uint32), c_uint32)(funcs[5])

paths = sys.argv[1:]
if not paths:
    paths = [
        r"Y:\Hip\软件\BatchRender\houdini-render-queue\houdini-render-queue.exe",
        r"\\192.168.0.110\Projects\Hip\软件\BatchRender\houdini-render-queue\houdini-render-queue.exe",
        r"C:\BatchRender\houdini-render-queue\houdini-render-queue.exe",
        r"file://192.168.0.110/Projects/Hip/",
    ]

for p in paths:
    z = c_uint32(999)
    hr = MapUrlToZone(pp, p, byref(z), 0)
    hr32 = hr & 0xFFFFFFFF
    if hr32 == 0:
        print("zone=%-3d %-10s  %s" % (z.value, ZONE_NAMES.get(z.value, "?"), p))
    else:
        print("HRESULT=0x%08X                 %s" % (hr32, p))

# 注意：不要在这里调 ProcessUrlAction(URLACTION_SHELL_EXECUTE_HIGHRISK)。
# 带上 PUAF_DEFAULT 会把「打开文件 - 安全警告」真弹出来并挂住脚本，只能强杀。
