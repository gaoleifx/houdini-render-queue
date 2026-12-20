# 把一台电脑接入 HRQ：Agent 执行手册（全角色版）

> **读者是 AI Agent，不是人。** 人类照着做的版本在 [`join-machine.md`](join-machine.md)，
> 只配「渲染节点」的简版在 [`agent-join-worker.md`](agent-join-worker.md)。
>
> 本手册覆盖**三种角色**：调度中心（`--listen`）、渲染节点（`--worker`）、操作端（`--client`）。
> 每一步都给了可直接执行的命令和**精确到字符串**的判据。
> 判据不是「大概看到连上了」，而是「日志里出现这一行、并且是本轮的」。

---

## 0. 先判定：这台机器要当什么

### 0.1 三种角色

| 角色 | 启动方式 | 有界面 | 持有队列 | 能提交 | 能执行 |
|---|---|---|---|---|---|
| **调度中心** | `--listen 7878 --token XXX` | ✅ | ✅ **唯一** | ✅ | ✅（本机也出算力） |
| **渲染节点** | `--worker --connect <中心>:7878 --token XXX` | ❌ | ❌ | ❌ | ✅ 只执行 |
| **操作端** | `--client <中心>:7878 --token XXX` | ✅ | ❌ 只读快照 | ✅ 只能取消自己的 | ❌ |

一个进程只能是一个角色。**调度中心全局只有一台**，所有操作端和渲染节点都连它，
队列只有一份，按提交顺序严格串行——A 机提交的任务全跑完，自动开工 B 机的。

### 0.2 判定表（按操作者的话选角色）

| 操作者的意思 | 角色 |
|---|---|
| 「这台是主机 / 服务器 / 队列在这台」 | 调度中心（**一台就够，别配第二台**） |
| 「这台只管渲染」「加一台渲染机」「算力不够了」 | 渲染节点 |
| 「我想用这台电脑提交任务、看进度、取消自己的任务」 | 操作端 |
| 「又要提交又要出算力」 | **开两个进程**：操作端（有界面）+ 渲染节点（后台），见 §5.3 |
| 没说清楚 | **停下问**，不要默认选 |

### 0.3 三条硬约束（选错会白干）

1. **版本**：调度中心与操作端必须是**同一份 exe**。渲染节点可以用老版本
   （协议版本 `PROTO` 没变，`Hello.role` 有默认值），但同一份最省事。
2. **共享盘**：所有机器看到的工程路径必须**完全一致**（同盘符、同 UNC 路径）。
   不一致的话，任务在调度中心排得进去，到了 worker 上打不开 hip。
   **这不是靠配置能救的，必须统一存储**。
3. **只允许一台调度中心**。两台各自开监听 = 两套队列，两边各跑各的，看起来「都正常」，
   实际任务分散、互不可见。

---

## 1. 开工前：向操作者索取这几个值

不要用默认值猜。缺任何一项就停下来问。

| 参数 | 说明 | 能否自动获得 |
|---|---|---|
| `ROLE` | `master` / `worker` / `client` | 按 §0.2 判定；判不出就问 |
| `MASTER` | 调度中心地址 `IP:端口`。渲染节点也可写 `auto`（UDP 广播自动找） | 能。`auto` 可用；同机多开时必须显式给 |
| `TOKEN` | 调度中心设备面板显示的 6 位口令 | **不能**，必须问人 |
| `BINDIR` | 本机放程序的目录，默认 `D:\HRQ` | 能。D 盘不存在就换 `C:\HRQ` 并说明 |
| `SRC` | 程序来源（调度中心的程序目录，或共享盘 `dist\`） | 给了就直接拷，省得人再传 |
| `NAME` | 本机在面板里显示的名字（默认取 `COMPUTERNAME`） | 能，默认即可 |
| `HIP` | 一个**真实**的、要参与渲染的 `.hip` 路径（渲染节点必填） | 不能，必须问人 |
| `OUTDIR` | 渲染输出目录（渲染节点用来验证可写） | 默认取 `HIP` 同级 |

**遇到以下任一情况立即停止并汇报，不要猜着往下走**：拿不到口令 / 拿不到真实 hip 路径 /
需要装或升级 Houdini 或插件包 / 共享盘路径无法统一 / 主控侧防火墙没放行而你没有主控权限。

---

## 2. 阶段 A：环境探测（先跑，读完再动手）

以管理员身份开 PowerShell，整段粘贴执行。**不要边探测边改东西。**

```powershell
$ErrorActionPreference = 'SilentlyContinue'
"=== OS / 身份 ==="
"computer    = " + $env:COMPUTERNAME
"os          = " + (Get-CimInstance Win32_OperatingSystem).Caption
"admin       = " + (([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))

"=== Houdini ==="
"env_HRQ_HYTHON = " + $env:HRQ_HYTHON
$hys = @()
foreach ($root in 'C:\Program Files\SideFX','D:\SideFX','D:\Program Files\SideFX','E:\SideFX') {
  if (Test-Path $root) {
    $hys += Get-ChildItem $root -Directory | Where-Object { $_.Name -like 'Houdini*' } |
            ForEach-Object { Join-Path $_.FullName 'bin\hython.exe' } | Where-Object { Test-Path $_ }
  }
}
"hython_found = " + ($hys -join ' | ')

"=== 程序目录 ==="
foreach ($d in 'D:\HRQ','C:\HRQ','C:\BatchRender\houdini-render-queue','D:\houdini-render-queue\dist') {
  $e = "$d\houdini-render-queue.exe"
  if (Test-Path $e) {
    $f = Get-Item $e
    "{0,-42} exe=True  {1,12:N0} B  {2:yyyy-MM-dd HH:mm:ss}  py={3}" -f $d, $f.Length, $f.LastWriteTime, (Test-Path "$d\python\render.py")
  } else {
    "{0,-42} exe=False" -f $d
  }
}

"=== 网络 ==="
Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } |
  ForEach-Object { "local_ip    = {0}  ({1})" -f $_.IPAddress, $_.InterfaceAlias }

"=== 已有实例 ==="
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  ForEach-Object { "pid={0}  cmd={1}" -f $_.ProcessId, $_.CommandLine }

"=== 日志 ==="
"worker_log  = $env:TEMP\HoudiniRenderQueue\worker.log  (exists=" + (Test-Path "$env:TEMP\HoudiniRenderQueue\worker.log") + ")"
```

把输出**完整保存**，后面每个分支都基于这些值判断。

### 2.5 连通性预检（只对 worker / client，30 秒排除网络问题）

`MASTER` 是显式地址时先测端口，别等起完进程才从日志里发现连不上：

```powershell
Test-NetConnection <主控IP> -Port 7878 -InformationLevel Quiet
```

- `True` → TCP 通，继续。
- `False` → 先解决网络，否则后面每一步都白做。顺序：调度中心是否已开多机 →
  中心防火墙是否放行 TCP 7878 入站 → IP 是否写错。

`MASTER = auto` 时没法预检，直接进 §5.2，靠 worker 日志里「找到主控」/「没找到主控」判断。

---

## 3. 阶段 B：判定分支

先看「已有实例」这一行，**再**看别的。

| 探测结果 | 判定 | 动作 |
|---|---|---|
| 已有 `--listen` 进程 | 这台已经是调度中心 | **停下**，汇报 pid 与命令行，问是否重配 |
| 已有 `--worker` 进程 | 这台已经是渲染节点 | **停下**，汇报 pid，问是否重配 |
| 已有 `--client` 进程 | 这台已经是操作端 | **停下**，汇报 pid，问是否重配 |
| 没有实例 + 角色=操作端 | 走 §5.3 | 不需要 Houdini，但**需要** `python\`（节点列表分析） |
| 没有实例 + 角色=渲染节点 + `hython_found` 为空 + `HRQ_HYTHON` 有值且存在 | 用自定义 hython | 走 §4，用 `HRQ_HYTHON` 那个 |
| 没有实例 + 角色=渲染节点 + 两者都空 | 本机没有 Houdini | **停下**，汇报「需先装 Houdini（版本见 hip 制作版本）」 |
| 某个目录 `exe=True py=True` | 程序已就位 | 跳到 §5，但**必须**先做 §4.2 的版本一致性比对 |
| 全部 `exe=False` | 需要拷程序 | 走 §4 |

`BINDIR` 不存在（比如没有 D 盘）就换 `C:\HRQ`，并在汇报里说明。

---

## 4. 阶段 C：准备程序目录

### 4.1 建目录并拷文件

```powershell
$SRC='<SRC 的实际路径>'; $BINDIR='D:\HRQ'
New-Item -ItemType Directory -Force -Path $BINDIR | Out-Null
Copy-Item "$SRC\houdini-render-queue.exe" $BINDIR -Force
# 先删目标 python 再拷：目标已存在时 Copy-Item -Recurse 会套成 python\python。
# 删的只是刚建的 $BINDIR 下的副本，不碰任何源文件。
Remove-Item "$BINDIR\python" -Recurse -Force -ErrorAction SilentlyContinue
Copy-Item "$SRC\python" "$BINDIR\python" -Recurse -Force
```

拷完必须过 §4.2。出现 `D:\HRQ\python\python\render.py` 就是嵌套了，删掉重来。

`SRC` 没值：**停下**，请操作者把程序目录（含 `python\` 子目录）传到本机再继续。

### 4.2 硬性结构校验 + 版本一致性（不通过就别往下走）

```powershell
$BINDIR='D:\HRQ'
"exe : " + (Test-Path "$BINDIR\houdini-render-queue.exe")
"py1 : " + (Test-Path "$BINDIR\python\render.py")
"py2 : " + (Test-Path "$BINDIR\python\analyze.py")
Get-Item "$BINDIR\houdini-render-queue.exe" |
  ForEach-Object { "size= {0:N0} B  time= {1:yyyy-MM-dd HH:mm:ss}" -f $_.Length, $_.LastWriteTime }
```

必须满足：

- `exe=True`、`py1=True`（`py2` 也应为 True）
- **`python` 目录与 exe 同一层**，目录名不能改（程序按 `<exe目录>\python\render.py` 找脚本）
- 程序目录在**本地盘**，不要放共享盘运行
- 比对字节数与时间戳：与调度中心那份**完全一致**才算同一版本。
  不一致就重拷，不要「先跑起来再说」——协议/行为对不上时的报错很难归因。

> `Test-Path` 对共享盘返回 False 但文件确实在：多半是本机没映射那个盘符。
> **停下汇报**，让人处理映射，不要自己 `net use` 造一个。

### 4.3 需要时设置 `HRQ_HYTHON`

只在两种情况设：Houdini 装在非标准路径，或要用包装脚本。

```powershell
setx HRQ_HYTHON "D:\SideFX\Houdini 21.0.596\bin\hython.exe"
```

设完必须**新开终端**才生效（`setx` 不影响当前会话）。

> 坑：`HRQ_HYTHON` 路径里若有一段长得像版本号（纯数字点分，如 `21.0.596`），
> 程序会把它当那个版本参与匹配。包装脚本别放在含版本号形态的目录里。

---

## 5. 阶段 D：按角色配置与启动

### 5.1 角色 = 调度中心（`master`）

这是**唯一**持有队列的机器，配置最重。

#### 5.1.1 防火墙（只在这一台加）

```powershell
# TCP 7878 入站：渲染节点和操作端都连这个口
New-NetFirewallRule -DisplayName "HRQ scheduler TCP 7878" -Direction Inbound -Protocol TCP -LocalPort 7878 -Action Allow
# UDP 7877 出站默认允许；若本机出站策略收紧，确认允许发 UDP 广播
Get-NetFirewallProfile | Select-Object Name,DefaultOutboundAction
```

> 只有在用 `--connect auto`（广播发现）时才涉及 UDP 7877，而且**监听方是渲染节点**，
> 规则要加在**渲染节点**上，不是这里。调度中心只负责把广播包发出去。

#### 5.1.2 启动

```powershell
$BINDIR='D:\HRQ'
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--listen','7878','--token','<TOKEN>' `
  -WorkingDirectory $BINDIR
```

- `--listen 7878` = 启动即开多机（等价于界面里点「开启多机」）。
- 不给 `--token` 会自动生成一个 6 位口令并**存进库、跨重启不变**；
  但脚本化场景请显式给，省得去面板里抄。
- 想让它开机就绪：把这条做成桌面快捷方式（见 §5.3.4），不要写进注册表自启。

#### 5.1.3 确认自己开起来了

程序的日志在界面 LOG 面板（调度中心**不落日志文件**），命令行能拿到的只有启动是否成功：

```powershell
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  Where-Object { $_.CommandLine -like '*--listen*' } |
  ForEach-Object { "pid={0} listening" -f $_.ProcessId }
```

界面判据（截图或看屏幕）：

- 顶栏出现「设备 N」按钮
- 设备面板里头一行是**本机**，`多机已开启，等待其他机器接入`
- 顶栏/面板能看到 `--worker --connect <本机IP>:7878 --token <口令>` 这行接入命令

#### 5.1.4 顺手记下接入命令

```powershell
$BINDIR='D:\HRQ'; $out="$env:TEMP\netinfo.txt"
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--listen','7878','--token','<TOKEN>','--net-info' `
  -NoNewWindow -Wait -RedirectStandardOutput $out
Get-Content $out -Encoding UTF8
```

输出包含本机局域网 IP、端口、口令和一条现成的 `--worker` 命令：

```
本机局域网地址：192.168.0.51
监听端口：7878
口令：TEST01
其他机器运行：houdini-render-queue.exe --worker --connect 192.168.0.51:7878 --token TEST01
```

**把最后那条命令原样交给渲染节点那边**，比让人手抄 IP 靠谱。

> 为什么必须这么写：这个 exe 是 GUI 子系统（`windows_subsystem = "windows"`），
> 直接 `& "$exe" --net-info` 或 `> file` 重定向在 PowerShell 里拿到的是**空文件**。
> 只有 `Start-Process -RedirectStandardOutput` 能捕获。
> 若 `Get-Content -Encoding UTF8` 出来是乱码，改用默认编码读一次；中文乱码不影响判定，
> 看 IP、端口、`--token` 后面的 ASCII 即可。

### 5.2 角色 = 渲染节点（`worker`）

#### 5.2.1 先验证「Houdini 能打开这个工程」（最重要，不许跳）

这一步同时验证三件事：版本对不对、插件包缺不缺、共享盘路径通不通。
跳过它，问题会在派活时才炸，而且归因更难。

```powershell
$BINDIR='D:\HRQ'; $HIP='<HIP 的实际路径>'; $out="$env:TEMP\probe.txt"
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--probe-version', "`"$HIP`"" `
  -NoNewWindow -Wait -RedirectStandardOutput $out
Get-Content $out
```

输出形如：

```
已安装: ["22.0.508", "21.0.596", "20.5.684"]
D:\...\sh010.hip -> 制作版本 Some("21.0.596") -> 使用 Some("21.0.596")
```

`-> 使用` 后面那个版本就是程序会给这个工程选的 hython。**中文若显示为乱码，看 `Some("…")`
里的版本号即可，不影响判定。**

| 输出片段 | 含义 | 下一步 |
|---|---|---|
| `已安装: [...]` 里有 hip 的版本 | 版本匹配 | 用列表里那个 hython 做下一步 |
| `已安装: [...]` 非空但没这个版本 | 版本不完全匹配 | 仍可试：单一安装版本时程序会兜底；能打开就继续，打不开停下 |
| `已安装: []` | 没扫到 Houdini | 回 §4.3 设 `HRQ_HYTHON`，再跑一次 |

然后直接试加载：

```powershell
& "D:\SideFX\Houdini 21.0.596\bin\hython.exe" -c "import hou; hou.hipFile.load(r'<HIP 的实际路径>'); print('LOAD-OK')"
```

| 输出 | 判定 | 动作 |
|---|---|---|
| 含 `LOAD-OK` | 三项全过 | 继续 |
| `Bad node type` / `Unknown operator` | 缺第三方插件包 | **停下**，贴缺的 node type，请示是否拷 `Documents\houdiniXX.Y\packages\` |
| 文件找不到 / 路径无效 | 共享盘路径没统一 | **停下**，汇报本机实际能看到的路径形态 |
| license / 许可相关错误 | 许可不可用 | **停下**，贴原文 |
| 卡住超过 300 秒 | 工程过大或许可被占 | 按超时处理，**停下**汇报 |

再验输出目录可写：

```powershell
$OUT='<OUTDIR 的实际路径>'
Set-Content -Path "$OUT\hrq-write-test.txt" -Value "ok" -ErrorAction Stop
Get-Content "$OUT\hrq-write-test.txt"
Remove-Item "$OUT\hrq-write-test.txt"
```

写不进去就**停下**汇报——输出目录不可写会让任务在预检阶段全军覆没。

#### 5.2.2 启动

```powershell
$BINDIR='D:\HRQ'
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--worker','--connect','<调度中心IP>:7878','--token','<TOKEN>','--host','<NAME>' `
  -WorkingDirectory $BINDIR
```

- `--connect auto` 可以自动找（UDP 广播），但**同机多开时只能显式给地址**。
- `--host` 只影响面板里显示的名字，不给就取 `COMPUTERNAME`。
- **不要加 `--slots`。** 默认 1 是有意的：Houdini 单实例常吃 8–32 GB，
  1 槽已经是「一台机器一个 hython」。要加也只在内存余量 > 单实例峰值 2 倍时，
  并在汇报里标出来。
- `-WorkingDirectory` 必须设成 `$BINDIR`，否则脚本路径可能解析到别处。

#### 5.2.3 3 秒内确认进程活着

```powershell
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  Where-Object { $_.CommandLine -like '*--worker*' } |
  ForEach-Object { "pid={0} started_ok" -f $_.ProcessId }
```

有输出 = 起来了。没输出 = 立刻退出，去读 §6.1 的日志归因，**不要盲目重启第二次**
（口令错重启一百次也一样，还会刷一堆拒绝记录）。

### 5.3 角色 = 操作端（`client`）

操作端有完整界面，只是队列归对端。**能做的事**：提交任务、取消/移除自己的任务、
上下移自己的任务、改自己的帧范围、开始/暂停/重跑队列、看所有人的进度。
**不能做的事**：取消别人的任务、改 worker 槽位、开关多机、调并发/重试。

#### 5.3.1 操作端也需要 `python\`

节点列表解析、帧范围/输出分析走 `<exe目录>\python\`，所以 §4 的拷贝步骤一步都不能少。
本机**不需要**装 Houdini——提交时传的是调度中心能识别的 hip 版本，实际执行在渲染节点上。

#### 5.3.2 启动

```powershell
$BINDIR='D:\HRQ'
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--client','<调度中心IP>:7878','--token','<TOKEN>','--host','<NAME>' `
  -WorkingDirectory $BINDIR
```

- **不要加 `--listen`**：操作端再开监听就是第二套队列。程序会忽略并打一行提示。
- `--host` 建议显式给一个易辨认的名字（如 `PC-ART-02`），它会出现在任务卡片的「来自 X 机」上。

#### 5.3.3 判据（三处都要对上）

| 位置 | 应该看到 |
|---|---|
| 顶栏状态文字 | `↔ <地址>（<调度中心主机名>）` |
| LOG 面板首行 | `已连接到调度中心 <名字>，队列 N 个任务`（N 可能是 0） |
| 队列区 | 其他机器提交的任务带「来自 X 机」标签，且 ▲▼× 是淡的（点不动） |
| 设备/并发按钮 | 并发、重试相关控件**不显示**（操作端无权改） |

#### 5.3.4 给它做个桌面快捷方式（推荐，省得每次记参数）

首选（COM 被安全策略拦住时用下面的兜底）：

```powershell
$BINDIR='D:\HRQ'
$ws  = New-Object -ComObject WScript.Shell
$lnk = $ws.CreateShortcut("$env:USERPROFILE\Desktop\HRQ 提交任务.lnk")
$lnk.TargetPath       = "$BINDIR\houdini-render-queue.exe"
$lnk.Arguments        = '--client 192.168.0.51:7878 --token <TOKEN> --host <NAME>'
$lnk.WorkingDirectory = $BINDIR
$lnk.IconLocation     = "$BINDIR\houdini-render-queue.exe,0"
$lnk.Save()
"created: $env:USERPROFILE\Desktop\HRQ 提交任务.lnk"
```

兜底：在程序目录写一个 `HRQ-client.cmd`（**路径必须全 ASCII**，否则中文会乱码），
桌面上放它的快捷方式，或直接把 `.cmd` 拖到桌面：

```bat
@echo off
start "" "%~dp0houdini-render-queue.exe" --client 192.168.0.51:7878 --token TOKEN --host PC-B
```

`.cmd` 里的 `%~dp0` = 脚本所在目录，所以整个目录搬到别处也不用改。

「又要提交又要出算力」的机器：先按 §5.3 起操作端（有界面），再按 §5.2 起一个
`--worker` 进程（无界面，后台跑）。两个进程互不干扰，worker 那个不碰数据库。

#### 5.3.5 无人值守地验证链路（可选，推荐给 Agent）

不想靠看界面判断时，用协议探针从第三方视角验一遍：

```powershell
python devtest\client_probe.py --master <调度中心IP>:7878 --token <TOKEN> --host PROBE-01
```

输出里有 `（调度中心 <名字>，本机报的身份 PROBE-01）` 和一串队列行 = 调度中心可达、
口令正确、协议同版本。**这只读取队列，不提交任务**（不加 `--submit` 时不会写库）。

---

## 6. 阶段 E：验收判据（精确字符串）

### 6.1 渲染节点的日志（唯一落文件的角色）

路径：`%TEMP%\HoudiniRenderQueue\worker.log`，追加写，可能有历史行——**只看最后一次启动之后的**。

```powershell
Get-Content "$env:TEMP\HoudiniRenderQueue\worker.log" -Tail 30
```

每行形如 `HH:mm:ss  [HRQ worker] …`。

| 日志片段（精确） | 判定 | 说明 |
|---|---|---|
| `[HRQ worker] 已接入主控` | ✅ **成功** | 可能带后缀 `，接管 N 块`（断线重连接管），同样算成功 |
| `[HRQ worker] 找到主控 <名字>（<地址>）` | 中间态 | 只说明发现成功，**不算通**，继续等接入行 |
| `[HRQ worker] 主控拒绝接入：口令不对，看主控设备面板里的 token` | ❌ 口令错 | 进程以退出码 3 结束。回 §1 重新要口令 |
| `[HRQ worker] 主控拒绝接入：协议版本 2 ≠ 3，两端 exe 要同版本` | ❌ 版本不符 | 两端 exe 不是同一份，回 §4 重拷 |
| `[HRQ worker] 主控协议 N，本机 M，退出` | ❌ 版本不符 | 退出码 2。两端 exe 不是同一份，回 §4 重拷 |
| `[HRQ worker] 连不上 <地址>：…` | ❌ 网络/防火墙 | 见 §7 |
| `[HRQ worker] 没找到主控` | ❌ 发现失败 | 中心没开多机，或 UDP 7877 被拦 |
| `[HRQ worker] 监听发现端口 7877 失败` | ❌ 端口占用 | 本机已有别的 worker 在跑，或同机多开。改用显式 `--connect` |
| `收到协议 N 的主控广播，无视（本机 M）` | ❌ 版本不符 | 广播方是老版本，两端升级到同一份 |

**成功 = 出现「已接入主控」，且之后没有「连接结束」或「连不上」。**

### 6.2 操作端的判据

见 §5.3.3。关键字符串是 LOG 面板的 `已连接到调度中心`，
以及断线时变成 `与调度中心 <地址> 的连接断了：…（N 秒后重连）` + 状态栏
`未连接调度中心`。操作端会自己按 1→2→4→5 秒退避重连，不需要人去重启。

### 6.3 调度中心侧的确认（需要人配合）

调度中心的日志在界面 LOG 面板，不落文件。**唯一能证明「真的接上了」的是**：

- 设备面板多出渲染节点那一行（名字、槽位、忙/闲）
- LOG 出现 `<名字> 以操作端接入`（操作端）；worker 侧对应的是设备行出现
- 派活后 LOG 出现 `派给 <名字>（N 帧）`

没人配合时，把结论写成「本机侧已接入，未确认调度中心侧」，**不要写成「配置完成」**。

### 6.4 三方联合验收（一次性把整条链路走通）

| 步 | 在哪做 | 动作 | 期望 |
|---|---|---|---|
| 1 | 调度中心 | 起 `--listen` | 设备面板出现本机行 |
| 2 | 渲染节点 | 起 `--worker` | 本机日志「已接入主控」；中心设备面板出现该行 |
| 3 | 操作端 | 起 `--client` | 顶栏 `↔ 地址（名字）`；LOG「已连接到调度中心」 |
| 4 | 操作端 | 勾一个节点入队 | 中心 LOG `收到 N 个新任务，已归入对应工程分组`；操作端队列出现卡片带「来自 <操作端名字>」 |
| 5 | 操作端 | 点「开始」 | 中心 LOG `<名字> 点了「start」`；worker 日志出现「派给」/帧进度 |
| 6 | 另一台操作端 | 也提交一个任务 | 卡片排在后面（严格串行）；前一个跑完才开工 |
| 7 | 操作端 A | 试图取消 B 的任务 | ▲▼× 是灰的；即便构造请求，中心 LOG 也会拒绝 |

---

## 7. 失败归因表

| 现象 | 先查什么（具体命令） | 判定 | 处置 |
|---|---|---|---|
| 进程立刻消失 | `Get-Content "$env:TEMP\HoudiniRenderQueue\worker.log" -Tail 10` | 看最后一行 | 按对应行处理 |
| worker `连不上` | `Test-NetConnection <IP> -Port 7878` | `False` | ①中心没开多机 ②中心防火墙没放行 TCP 7878 ③IP 写错 |
| worker `连不上` 但 TCP 通 | 核对端口是否与中心一致 | 端口不符 | 用面板给的端口 |
| worker `没找到主控` | `Test-NetConnection <IP> -Port 7878` 通但发现失败 | UDP 被拦 / 跨网段 | 改用显式 `--connect IP:端口` |
| worker `监听发现端口 7877 失败` | `Get-NetUDPEndpoint -LocalPort 7877` | 被占用 | 改用显式 `--connect` |
| `主控拒绝接入：口令` | 比对面板口令 | 不一致 | 重新要口令；注意大小写、别带空格 |
| `主控拒绝接入：协议版本` | 比两端 exe 字节数/时间戳 | 不同版本 | 从调度中心重拷 |
| 操作端一直「未连接调度中心」 | `Test-NetConnection <IP> -Port 7878` | 通 | 看 LOG 里的 `连不上（…）` / `服务器拒绝`，按原因处理 |
| 操作端 LOG `服务器拒绝了这次操作：…` | 看 why 原文 | 多半是越权或任务已不在 | 只操作自己提交的任务；刷新队列后重试 |
| 操作端能看到队列但按钮点不动 | 看卡片是否带「来自 X 机」 | 别人的任务 | 正常行为，不是 bug |
| 中心日志 `--listen 已忽略` | 是否同时给了 `--client` | 角色冲突 | 一个进程只能一个角色 |
| 接单后 `Bad node type` | 见 §5.2.1 | 缺插件包 | 停下请示 |
| 接单后长时间无 `##DONE` | 任务管理器看 hython 是否吃 CPU | 不干活 | 许可问题或许可被占，停下汇报 |
| 任务卡在「执行中」 | worker 日志是否有 `连接结束` | 断线 | 15 秒后中心把帧退回队列；等重连 |
| 关掉中心再开，`AddrInUse` | 中心日志原文 | 端口占用 | 已在代码里用 socket2 `reuse_address` + listener 寄存解决；仍报就是**另一个进程**占着，`Get-NetTCPConnection -LocalPort 7878` 查 pid |
| 重启中心后渲染节点没回来 | worker 日志 | `N 秒后重试` 循环 | 正常，5 秒内会自己连回来；口令变了才会失败 |

---

## 8. 汇报格式（照这个写，别自由发挥）

```
## HRQ 接入结果

结论：成功 / 部分成功（本机已就绪，未确认调度中心侧）/ 失败（卡在第 N 步）
角色：调度中心 / 渲染节点 / 操作端

本机信息
  computer      : PC-ART-02
  IP            : 192.168.0.77
  OS            : Windows 11 Pro
  程序目录      : D:\HRQ（exe 19,955,200 B / 2026-11-29 18:39:26）
  hython        : D:\SideFX\Houdini 21.0.596\bin\hython.exe（操作端此行写「不适用」）
  HRQ_HYTHON    : 未设置
  进程          : pid 18342（--client 192.168.0.51:7878 --token 已设置 --host PC-ART-02）

执行结果
  程序结构校验   : ✅ exe + python\ 同层，字节数与中心一致
  hip 加载验证   : ✅ LOAD-OK（渲染节点才需要）
  输出目录可写   : ✅
  端口连通       : ✅ TCP 7878
  连接调度中心   : ✅ LOG 出现「已连接到调度中心 A」
  桌面快捷方式   : ✅ 已创建「HRQ 提交任务.lnk」

未做的事 / 需要人决定
  - 未确认调度中心设备面板（无人配合）。请中心侧确认是否出现 PC-ART-02
  - 未调整槽位，保持默认 1
```

失败时把「执行结果」换成卡住的步骤 + 原始报错**原文**（贴原文，不要转述）。

---

## 9. 禁止事项（很容易越界，重复一遍）

1. 不要装/升级 Houdini、不要装插件包、不要改 `packages` 目录。
2. 不要结束不属于你的 `houdini-render-queue` 进程。这台可能同时是调度中心。
3. 不要用 `--slots` > 1 做首次接入。
4. 不要在没口令时反复重试（会持续触发拒绝接入）。
5. 不要在共享盘上运行程序。
6. 不要为连通而关闭/放宽防火墙、改网络位置类型。
7. 不要配第二台调度中心（两套队列，任务会分散）。
8. 不要回显完整口令到公开日志；汇报里写「已设置」或只留后两位。
9. 操作端不要加 `--listen`；渲染节点不要加 `--client`（一个进程一个角色）。

---

## 10. 回滚（只停进程，不动系统配置）

```powershell
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  Where-Object { $_.CommandLine -like '*--worker*' -or $_.CommandLine -like '*--client*' } |
  ForEach-Object { Stop-Process -Id $_.ProcessId -Force; "stopped {0} {1}" -f $_.ProcessId, $_.CommandLine }
```

- 已完成的帧不会丢（记在调度中心的库里）。
- 若 §4.3 设过 `HRQ_HYTHON` 且不再需要：
  `[Environment]::SetEnvironmentVariable('HRQ_HYTHON',$null,'User')`
- 调度中心若加过防火墙规则：`Remove-NetFirewallRule -DisplayName "HRQ scheduler TCP 7878"`
- 桌面快捷方式：删掉 `$env:USERPROFILE\Desktop\HRQ 提交任务.lnk`
- 彻底移除：删 `$BINDIR` 目录 + `%TEMP%\HoudiniRenderQueue\`（含 worker.log）。
- 渲染节点、操作端都没有加过任何防火墙规则，无需清理。

---

## 附：一句话顺序

> **判定角色** → 探测 → 拷程序（exe + `python\` 同层，字节数与中心一致）
> → 〔渲染节点〕`--probe-version` 定版本 → hython 试开 hip 看 `LOAD-OK` → 验输出目录可写
> → 〔调度中心〕放行 TCP 7878 → `--listen 7878 --token` → `--net-info` 抄接入命令
> → 〔操作端〕`--client IP:7878 --token --host` → 做桌面快捷方式
> → 起进程 → 按 §6 的精确字符串验收 → 请中心侧确认面板 → 按 §8 汇报。

相关文档：
[`multi-client.md`](multi-client.md)（多操作端协议与设计）、
[`multi-machine.md`](multi-machine.md)（多机执行协议与设计）、
[`join-machine.md`](join-machine.md)（人类版步骤）、
[`agent-join-worker.md`](agent-join-worker.md)（只配渲染节点的简版）。
