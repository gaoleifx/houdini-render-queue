# 任务：把本机接入 HRQ 渲染队列（Agent 执行手册）

> **读者是 AI Agent，不是人。** 人类照着做的版本在 [`join-machine.md`](join-machine.md)。
>
> 本文的每一步都给了可直接执行的命令和**精确到字符串**的判据。
> 判据不是「大概看到连上了」，而是「日志里出现这一行、并且时间戳是本轮的」。

---

## 0. 任务与边界

**目标**：把当前这台 Windows 机器配置成 HRQ（Houdini Render Queue）的渲染节点，
接入局域网内某台主控机的队列，并确认它真的能接活。

**你可以自主做的**：

- 创建/拷贝目录、设置用户级环境变量（`setx`）
- 启动 worker 进程、读日志、按日志判定
- 在本机做只读探测（`Test-NetConnection`、`Test-Path`）

**你不需要做的**（重要，别多做）：

- **本机不需要开任何防火墙入站规则**。worker 是主动往外连的一方，
  防火墙规则要加在**主控机**上（TCP 7878 入站 + UDP 7877 入站）。
  如果你发现本机没开 7878，那不是问题。
- 本机不需要访问主控的数据库。只有主控碰 SQLite，本机不共享 `%APPDATA%`。

**你绝对不要做的**：

- 装/升级 Houdini、装第三方插件包（这要人决定，装错版本会污染整台机器）
- 改共享盘的权限或路径结构
- 结束任何不是你自己启动的 `houdini-render-queue` 进程（主控可能就在这台机器上跑）
- 用 `--slots` 大于 1 启动（默认 1，原因见 §6）
- 在没拿到口令的情况下瞎试（会被主控记为拒绝接入）
- 为了连通而关闭/放宽本机防火墙

**遇到以下任一情况，立即停止并在汇报里说明，不要自己猜着往下走**：

| 停止条件 | 为什么不能自己搞定 |
|---|---|
| 拿不到口令 | 广播里不带口令（设计如此），只能问人 |
| 拿不到一个真实 hip 路径 | 无法验证版本与共享盘，跳过这一步等于把问题推迟到派活时才炸 |
| 需要安装 Houdini 或补插件包 | 版本与包组合要人确认 |
| 共享盘路径无法统一 | 涉及 NAS 权限/映射，改了会影响别人的工程 |
| 主控侧防火墙没放行，而你没权限改主控 | 规则要在主控机上加，本机改不了 |

---

## 1. 开工前：向操作者索取这 4 个值

不要用默认值猜。缺任何一项就停下来问。

| 参数 | 说明 | 能否自动获得 |
|---|---|---|
| `MASTER` | 主控地址 `IP:端口`，或字面量 `auto` | 能。用 `auto` 走 UDP 广播；但同机多开时必须显式给 |
| `TOKEN` | 主控设备面板显示的 6 位口令 | **不能**，必须问人 |
| `HIP` | 一个**真实**的、要参与渲染的 `.hip` 完整路径，尽量是共享盘路径 | 不能，必须问人 |
| `BINDIR` | 本机放程序的目录，默认 `D:\HRQ` | 能。默认即可，除非该盘不存在 |

可选：

| 参数 | 说明 |
|---|---|
| `SRC` | 程序来源目录（主控的程序目录或共享盘上的 `dist\`）。给了就直接拷，省得人再传 |
| `OUTDIR` | 渲染输出目录（默认取 `HIP` 同级或问人），用于验证可写 |

---

## 2. 阶段 A：环境探测（先跑，读完再决定）

一次性把关键事实抓出来，**不要边探测边改东西**。

以管理员身份开 PowerShell，整段粘贴执行：

```powershell
$ErrorActionPreference = 'SilentlyContinue'
"=== OS ==="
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
foreach ($d in 'D:\HRQ','C:\BatchRender\houdini-render-queue','D:\houdini-render-queue\dist') {
  "{0,-45} exe={1} py={2}" -f $d, (Test-Path "$d\houdini-render-queue.exe"), (Test-Path "$d\python\render.py")
}

"=== 网络 ==="
Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } |
  ForEach-Object { "local_ip    = {0}  ({1})" -f $_.IPAddress, $_.InterfaceAlias }

"=== 已有 worker ==="
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  ForEach-Object { "pid={0}  cmd={1}" -f $_.ProcessId, $_.CommandLine }

"=== 日志 ==="
"log_path    = " + "$env:TEMP\HoudiniRenderQueue\worker.log"
"log_exists  = " + (Test-Path "$env:TEMP\HoudiniRenderQueue\worker.log")
```

把输出**完整保存**。后面每个分支都基于这些值判断，别凭印象。

---

## 2.5 连通性预检（30 秒，先排除网络问题）

`MASTER` 是显式地址时先测端口，别等起完 worker 才从日志里发现连不上：

```powershell
Test-NetConnection 192.168.0.51 -Port 7878 -InformationLevel Quiet
```

- 返回 `True` → TCP 通，继续。
- 返回 `False` → 先把网络问题解决掉再往下走，否则后面每一步都会白做。
  常见顺序：主控是否已开启多机 → 主控防火墙是否放行 TCP 7878 → IP 是否写错。

`MASTER` 是 `auto` 时没法预检，直接进 §3，靠 worker 日志里「找到主控」/「没找到主控」判断。

---

## 3. 阶段 B：判定分支

按顺序过这张表，第一个命中的行就是你要走的路径。

| 探测结果 | 判定 | 动作 |
|---|---|---|
| 已有 worker 进程（命令行含 `--worker`） | 本机已经在当节点了 | **停下**，汇报已有的 pid 和命令行，问是否要重配 |
| `hython_found` 为空、但 `env_HRQ_HYTHON` 有值且文件存在 | 用自定义 hython | 走 §4，用 `HRQ_HYTHON` 那个 |
| `hython_found` 为空、`env_HRQ_HYTHON` 也为空 | 本机没有 Houdini | **停下**，汇报「需要先装 Houdini（版本见 hip 的制作版本）」 |
| `hython_found` 只有一个版本 | 版本唯一 | 记住它，走 §5 验证；注意 §5 的版本不符判定 |
| `hython_found` 有多个版本 | 需要挑 | 用 §5 的 `--probe-version` 让程序自己匹配，别手工猜 |
| 某个 `d` 下 `exe=True py=True` | 程序已就位 | 跳到 §5 |
| 全部 `exe=False` | 需要拷程序 | 走 §4 |

`BINDIR` 若不存在（比如没有 D 盘），换成 `C:\HRQ` 并在汇报里说明。

---

## 4. 阶段 C：准备程序目录

### 4.1 建目录并拷文件

`SRC` 有值（人给了来源目录）：

```powershell
$SRC='<SRC 的实际路径>'; $BINDIR='D:\HRQ'
New-Item -ItemType Directory -Force -Path $BINDIR | Out-Null
Copy-Item "$SRC\houdini-render-queue.exe" $BINDIR -Force
# 先删掉目标 python 再拷：目标已存在时 Copy-Item -Recurse 会套成 python\python。
# 这里删的只是你刚建的 $BINDIR 下的副本，不碰任何源文件。
Remove-Item "$BINDIR\python" -Recurse -Force -ErrorAction SilentlyContinue
Copy-Item "$SRC\python" "$BINDIR\python" -Recurse -Force
```

拷完**一定要看 §4.2 的校验**。如果出现 `D:\HRQ\python\python\render.py`，就是嵌套了，重来一遍。

`SRC` 没值：**停下**，请操作者把程序目录（含 `python\` 子目录）传到本机，再继续。

### 4.2 硬性结构校验（不通过就不要往下走）

```powershell
$BINDIR='D:\HRQ'
"exe : " + (Test-Path "$BINDIR\houdini-render-queue.exe")
"py1 : " + (Test-Path "$BINDIR\python\render.py")
"py2 : " + (Test-Path "$BINDIR\python\analyze.py")
Get-Item "$BINDIR\houdini-render-queue.exe" | ForEach-Object { "size= {0:N0} B  time= {1:yyyy-MM-dd HH:mm:ss}" -f $_.Length, $_.LastWriteTime }
```

必须满足：

- `exe = True`、`py1 = True`（`py2` 也应为 True）
- **`python` 目录与 exe 同一层**，目录名不能改（worker 按 `<exe目录>\python\render.py` 找脚本）
- 程序目录在**本地盘**，不要放共享盘运行
- 记录 exe 的字节数——后面和第 1 步拿到的清单比对，确保两端是同一份（协议版本必须一致）

> 如果 `Test-Path` 对共享盘路径返回 False 但文件确实在：可能是本机没映射那个盘符。
> 此时停下汇报，让人处理映射，不要自己 `net use` 造一个。

### 4.3 需要时设置 `HRQ_HYTHON`

只在下面两种情况设：Houdini 装在非标准路径，或要用包装脚本。

```powershell
setx HRQ_HYTHON "D:\SideFX\Houdini 21.0.596\bin\hython.exe"
```

设完必须**新开一个终端**才生效（`setx` 不影响当前会话）。

> 坑：`HRQ_HYTHON` 指向的路径里如果有一段长得像版本号（纯数字点分，如 `21.0.596`），
> 程序会把它当成那个版本参与匹配。包装脚本请放在不含版本号形态的目录里。

---

## 5. 阶段 D：验证「Houdini 能打开这个工程」

**这是整份手册最重要的一步。** 它同时验证三件事：版本对不对、插件包缺不缺、共享盘路径通不通。
跳过它，问题会在派活时才暴露，而且归因更难。

### 5.1 让程序自己算出版本

```powershell
$BINDIR='D:\HRQ'
$out = & "$BINDIR\houdini-render-queue.exe" --probe-version "<HIP 的实际路径>" 2>&1 | Out-String
$out
```

> **这个 exe 是 GUI 子系统（`windows_subsystem = "windows"`），裸调用可能看不到输出。**
> 上面用管道捕获；若 `$out` 为空，改成写文件再读：
>
> ```powershell
> & "$BINDIR\houdini-render-queue.exe" --probe-version "<HIP 的实际路径>" > "$env:TEMP\probe.txt" 2>&1
> Get-Content "$env:TEMP\probe.txt"
> ```
>
> 拿到空输出时**不要直接判定「没装 Houdini」**——先分清是捕获问题还是真的没有。

读输出：

| 输出片段 | 含义 | 下一步 |
|---|---|---|
| `已安装: [...]` 里有 hip 的版本 | 版本匹配 | 用列表里那个 hython 做 5.2 |
| `已安装: [...]` 非空但没有 hip 的版本 | 版本不完全匹配 | 5.2 仍然试：只有单一安装版本时程序会兜底用它；能打开就继续，打不开就停 |
| `已安装: []` | 没扫到 Houdini | 回 §4.3 设 `HRQ_HYTHON`，再跑一次本命令 |

### 5.2 直接试加载

用 5.1 选出的 hython（或 `HRQ_HYTHON` 那个）：

```powershell
& "D:\SideFX\Houdini 21.0.596\bin\hython.exe" -c "import hou; hou.hipFile.load(r'<HIP 的实际路径>'); print('LOAD-OK')"
```

判定：

| 输出 | 判定 | 动作 |
|---|---|---|
| 含 `LOAD-OK` | 三项全过 | 进 §6 |
| 含 `Bad node type` / `Unknown operator` | 缺第三方插件包 | **停下**，汇报缺的 node type，请示是否拷 `Documents\houdiniXX.Y\packages\` |
| 文件找不到 / 路径无效 | 共享盘路径没统一 | **停下**，汇报本机实际能看到的路径形态 |
| 含 license / 许可相关错误 | 许可不可用 | **停下**，汇报原文 |
| 卡住超过 300 秒 | 工程过大或许可被占 | 按超时处理，**停下**汇报 |

### 5.3 输出目录可写

```powershell
$OUT='<OUTDIR 的实际路径>'
Test-Path $OUT
Set-Content -Path "$OUT\hrq-write-test.txt" -Value "ok" -ErrorAction Stop
Get-Content "$OUT\hrq-write-test.txt"
Remove-Item "$OUT\hrq-write-test.txt"
```

写入成功才算过。失败就**停下**汇报（输出目录不可写会让任务在预检阶段全军覆没）。

---

## 6. 阶段 E：启动 worker

### 6.1 启动命令

`MASTER` 是显式地址：

```powershell
$BINDIR='D:\HRQ'
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--worker','--connect','192.168.0.51:7878','--token','48DYCQ' `
  -WorkingDirectory $BINDIR
```

`MASTER` 是 `auto`（靠广播自动找）：

```powershell
Start-Process -FilePath "$BINDIR\houdini-render-queue.exe" `
  -ArgumentList '--worker','--connect','auto','--token','48DYCQ' `
  -WorkingDirectory $BINDIR
```

**关于 `--slots`：不要加。** 默认 1，这是有意的：Houdini 单实例常吃 8–32 GB 内存，
1 槽已经是「一台机器一个 hython」。要加也只在确认内存余量 > 单实例峰值 2 倍时才加，
并且要在汇报里标出来。

**关于工作目录**：`-WorkingDirectory` 要设成 `$BINDIR`，否则脚本路径可能解析到别处。

### 6.2 启动后 3 秒内确认进程活着

```powershell
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  Where-Object { $_.CommandLine -like '*--worker*' } |
  ForEach-Object { "pid={0} started_ok" -f $_.ProcessId }
```

有输出 = 进程起来了。没有输出 = 立刻退出，去读日志归因（§8），**不要盲目重启第二次**
（口令错重启一百次也一样，而且会刷一堆拒绝记录）。

---

## 7. 阶段 F：验收

### 7.1 读日志的正确姿势

日志是**追加写**的，文件里可能有上一轮的历史行。判断只能看**最新一轮**。

```powershell
$log = "$env:TEMP\HoudiniRenderQueue\worker.log"
Get-Content $log -Tail 30
```

每行格式是 `HH:mm:ss  [HRQ worker] …`。以最后一次启动的时间为界，只看之后的行。

### 7.2 判据（必须精确匹配）

| 日志行（精确片段） | 判定 | 说明 |
|---|---|---|
| `[HRQ worker] 已接入主控` | ✅ **成功** | 也可能带后缀：`已接入主控，接管 N 块`（N 是断线重连接管），同样算成功 |
| `[HRQ worker] 找到主控 <名字>（<地址>）` | 中间态 | 只说明发现成功，**还不能算通**，继续等接入行 |
| `[HRQ worker] 主控拒绝接入：口令不对…` | ❌ 口令错 | 进程随即以退出码 3 结束。回 §1 重新要口令 |
| `[HRQ worker] 主控拒绝接入：协议版本…` | ❌ 版本不符 | 两端 exe 不是同一份，回 §4 重拷 |
| `[HRQ worker] 连不上 <地址>：…` | ❌ 网络/防火墙 | 回 §8 网络分支 |
| `[HRQ worker] 没找到主控。…` | ❌ 发现失败 | 主控没开多机，或 UDP 7877 被拦 |
| `[HRQ worker] 监听发现端口 7877 失败：…` | ❌ 端口占用 | 本机已有别的 worker 在跑，或同机多开。改用显式 `--connect` |

**成功 = 日志出现「已接入主控」，且之后没有「连接结束」或「连不上」。**

### 7.3 主控侧的确认（需要人配合）

你能看到的只有本机日志。**唯一能证明「真的在参与渲染」的是主控的「设备」面板出现本机这一行**，
以及日志列出现 `派给 …（N 帧）`。

如果操作者就在主控机旁，请在汇报里请其确认这一点。如果没有人配合，
就把结论写成「本机侧已接入，未确认主控面板」，**不要写成「配置完成」**。

---

## 8. 失败归因表

| 现象 | 先查什么（具体命令） | 判定 | 处置 |
|---|---|---|---|
| 进程立刻消失 | `Get-Content "$env:TEMP\HoudiniRenderQueue\worker.log" -Tail 10` | 看最后一行是什么语 | 按对应行处理 |
| `连不上` | `Test-NetConnection <IP> -Port <端口>` | `TcpTestSucceeded: False` | ①主控没开多机 ②主控防火墙没放行 TCP 7878 ③IP 写错 |
| `连不上` 但 TCP 通 | 看地址里的端口是否与主控一致 | 端口不符 | 用主控面板上给的端口 |
| `没找到主控` | `Test-NetConnection <主控IP> -Port 7878` 通但发现失败 | UDP 被拦/跨网段 | 改用显式 `--connect IP:端口` |
| `监听发现端口 7877 失败` | `Get-NetUDPEndpoint -LocalPort 7877` | 有其它进程占着 | 改用显式 `--connect` |
| `主控拒绝接入：口令` | 比对面板口令 | 不一致 | 重新要口令；注意大小写、别把空格带进去 |
| `主控拒绝接入：协议版本` | 比对两端 exe 字节数/时间 | 不同版本 | 从主控重拷一份 |
| 接单后 `Bad node type` | 见 §5.2 | 缺插件包 | 停下请示 |
| 接单后长时间无 `##DONE` | 任务管理器看 hython 是否在吃 CPU | 不干活 | 许可问题或许可被占，停下汇报 |
| 任务卡在「执行中」 | 本机日志是否有 `连接结束` | 断线了 | 15 秒后主控会把帧退回队列；检查网络后等重连 |

---

## 9. 汇报格式（照这个写，别自由发挥）

```
## HRQ 节点接入结果

结论：成功 / 部分成功（本机已接入，未确认主控侧）/ 失败（卡在第 N 步）

本机信息
  IP            : 192.168.0.77
  OS            : Windows 11 Pro
  程序目录      : D:\HRQ（exe 19,431,424 B / 2026-11-28 00:19:55）
  hython        : D:\SideFX\Houdini 21.0.596\bin\hython.exe
  HRQ_HYTHON    : 未设置
  worker pid    : 18342

执行结果
  程序目录就位   : ✅
  hip 加载验证   : ✅ LOAD-OK
  输出目录可写   : ✅
  worker 启动    : ✅
  接入主控       : ✅ 日志出现「已接入主控」（11:20:33）

未做的事 / 需要人决定
  - 未确认主控设备面板（无人配合）。请主控侧看一眼是否出现 WS-02 这一行
  - 未调整槽位，保持默认 1
```

失败时把「执行结果」换成卡住的步骤 + 原始报错原文（**贴原文，不要转述**）。

---

## 10. 禁止事项（重复一遍，因为很容易越界）

1. 不要装/升级 Houdini、不要装插件包、不要改 `packages` 目录。
2. 不要结束不属于你的 `houdini-render-queue` 进程。这台机器可能同时是主控。
3. 不要用 `--slots` > 1 做首次接入。
4. 不要在没口令时反复重试（会持续触发拒绝接入）。
5. 不要放共享盘上运行程序。
6. 不要为了连通而关闭/放宽本机防火墙、改网络位置类型。
7. 不要回显完整口令到公开日志里；汇报里写「已设置」即可，或只留后两位。

---

## 11. 回滚

只是停掉节点，不动任何系统配置：

```powershell
Get-CimInstance Win32_Process -Filter "Name='houdini-render-queue.exe'" |
  Where-Object { $_.CommandLine -like '*--worker*' } |
  ForEach-Object { Stop-Process -Id $_.ProcessId -Force; "stopped {0}" -f $_.ProcessId }
```

- 已完成的帧不会丢（记在主控的库里）。
- 如果 §4.3 设过 `HRQ_HYTHON` 且不再需要：`[Environment]::SetEnvironmentVariable('HRQ_HYTHON',$null,'User')`
- 本机没有加过任何防火墙规则，无需清理。
- 删掉 `$BINDIR` 目录即彻底移除。日志留在 `%TEMP%\HoudiniRenderQueue\worker.log`，可一并删除。

---

## 附：一句话版本的执行顺序

> 探测 → 拷程序（exe + `python\` 同层）→ `--probe-version` 定版本 → hython 试开 hip 看 `LOAD-OK`
> → 验输出目录可写 → `Start-Process` 起 worker（不加 `--slots`）→ 日志出现「已接入主控」= 成功
> → 请主控侧确认面板出现本机行 → 按 §9 汇报。

相关文档：`docs/join-machine.md`（人类版步骤）、`docs/multi-machine.md`（协议与设计）
