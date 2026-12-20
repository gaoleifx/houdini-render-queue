# 多操作端：多台电脑提交到同一条队列

> 状态：**P1 / P2 / P3 全部落地并验证**（2026.3.0）。协议、服务端、操作端界面、
> 帧范围编辑、上下移、断线重连都已可用；未做的边角见 §13.5。
> 给其他电脑做配置的执行手册见 [`agent-setup-machine.md`](agent-setup-machine.md)。
> 目标：任意一台装了 HRQ 的电脑都能提交任务，提交的任务汇入**同一条全局队列**，
> 按提交顺序串行执行——A 的任务全部跑完，自动开工 B 的。

---

## 0. 一句话

把现在的「主控」升级成**调度中心**，界面变成可以远程连接的**操作端**。
不引入新服务、不用第三方组件，复用现有 7878 端口、现有 NDJSON 协议、现有口令。

```
A 机界面 ─┐
B 机界面 ─┼─▶ 调度中心（Engine + SQLite + Hub）──▶ worker 01 / 02 / 03
C 机界面 ─┘        唯一写库，唯一持有队列
```

---

## 1. 已确认的四个决策

| 决策 | 选择 | 影响 |
|---|---|---|
| 顺序语义 | **严格串行**：一次只推进一个任务，任务内部可跨机分片 | 与现有调度循环完全一致，**不用改引擎** |
| 文件可见性 | **有统一共享盘，所有机器路径一致** | 不需要「任务亲和性」，任何任务都能派给任何机器 |
| 权限 | **只能操作自己提交的任务**；调度中心那台是全权 | `jobs` 增加 `owner`，服务端逐条校验 |
| 调度机 | **固定一台**，其他机器填它的地址 | 队列不分叉，不需要多主控互斥 |

---

## 2. 为什么改动比想象的小

三件事已经具备，不用重做：

1. **顺序语义已经是对的**。`queue.rs` 的派发循环 `position(...)` 只取队首第一个还有空闲帧的任务，
   把它切给所有空闲机器，喂完才轮到下一条。A 跑完自动开工 B 是现成的行为。
2. **只有主控写库**这条原则早就成立（`docs/multi-machine.md`）。客户端接入后依然只读快照，
   不存在两边各写一半的状态分叉。
3. **界面与引擎的耦合面很小**：`main.rs` 里只有 18 个 `Cmd` 出口，数据入口只有一条 `Event` 流。

所以这次是**换腿不换身子**：

```
今天： UI ──Cmd──▶ Engine（本地线程）──▶ Event 流 ──▶ UI
以后： UI ──Cmd──▶ [本地 Engine | 网络代理] ──▶ Event 流 ──▶ UI
```

---

## 3. 角色与能力矩阵

| 启动方式 | 角色 | 持有队列 | 提交 | 取消自己的 | 取消别人的 | 执行 |
|---|---|---|---|---|---|---|
| 双击（不带参数） | 独立单机 | 本地 | ✅ | ✅ | — | 本机（恒开） |
| `--listen 7878` | 调度中心 | ✅ 唯一 | ✅ | ✅ | ✅（管理员） | 本机 lane + worker（本机可关） |
| `--client <ip:port>`（新增） | 操作端 | ❌ 只读快照 | ✅ | ✅ | ❌ | 本机分析；**开了开关才执行** |
| `--worker --connect ...` | 算力节点 | ❌ | ❌ | ❌ | ❌ | 只执行（恒开） |

### 3.1 「本机是否加入渲染队列」（2026.3.1）

一个独立开关，设备面板里。**只管本机贡献不贡献算力，不影响提交任务**——提交权恒开。

| 角色 | 关掉之后 | 打不开的场景 |
|---|---|---|
| 调度中心 | 只调度不渲染：`Cmd::SetLocalJoin(false)`，本地 lane 一条不派 | — |
| 操作端 | 回到老行为（`slots=0`，纯提交端） | — |
| 独立单机 | 没有任何算力，队列永远不动 | **置灰为开**，不给关 |

要点：

- 操作端打开时，额外起一条 `role=Worker` 连接连**同一个主控**（`remote::LocalWorker`），
  派活/回报/失败换机/掉线退回全部复用 `--worker` 那条链路。所以一台机器能既提交又干活，
  不用再开第二个进程。
- 槽位数就是顶栏的「并发」。操作端改它会给主控发 `SlotsChanged`——主控按自己记的槽位派活，
  不通知的话改小之后还会照旧往这台压块。
- 关多机（回单机）时如果开关是关的，自动恢复为开：不然队列停在原地没人跑。
- 开关值存 `meta.join_pool`；`--listen` 起的调度中心会读回上次的选择，单机模式忽略它。
- `--worker` 角色等价于「开关恒开、无界面」，保留给没装界面的算力机。

一个进程仍然只有一个**主角色**；例外只有操作端那条附加的 worker 连接，它不持队列、不碰数据库。

---

## 4. 协议扩展

### 4.1 向后兼容的关键：PROTO 保持 2

`Msg::Hello` 增加一个字段，serde 默认值兜底：

```rust
#[derive(Serialize, Deserialize, Default)]
pub enum Role { #[default] Worker, Client }

Hello {
    seq, ver, host, slots, houdini, token, resume,
    #[serde(default)]
    role: Role,
}
```

好处：**老 worker 不用升级**。它不带 `role` → 反序列化成 `Worker`，行为与今天一致。
调度中心和操作端必须升级（只有新版本有客户端路由）。

### 4.2 新增消息（客户端 ↔ 调度中心）

| 方向 | 消息 | 字段 | 说明 |
|---|---|---|---|
| C → M | `Hello`（role=Client） | 复用现有 | 报到 |
| M → C | `ClientWelcome` | `master, proto, state, jobs, workers` | 首次全量 |
| C → M | `SubmitJobs` | `seq, jobs: Vec<JobSpecDto>` | 提交，服务端分配 `ord` |
| C → M | `CancelJobs` | `seq, ids: Vec<String>` | 取消（停当前帧后退出） |
| C → M | `RemoveJobs` | `seq, ids: Vec<String>` | 从队列移除 |
| C → M | `SetFrames` | `seq, id, frames: String` | 改帧范围（`1052,1055-1060`） |
| C → M | `MoveJob` | `seq, id, delta: i32` | 上移 / 下移 |
| C → M | `QueueCtrl` | `seq, action: Start|Pause|RestartAll` | 起停 |
| M → C | `Snapshot` | `seq, state, jobs, workers` | 推送，**节流 100ms** |
| M → C | `Ack` | `seq, ok, why` | 请求结果（权限不足就在这里回） |

`JobSpec` 里有 `PathBuf`，需要 `JobSpecDto`（全 String）做传输。现有 `Assign` 已经是这个思路。

**命名注意**：现有 `Msg::Cancel{job, chunk}` 是分片级、给 worker 的；客户端的 `CancelJobs` 是任务级，两者并存不冲突。

### 4.3 快照的来源

`Event::Queue(Vec<JobView>)` 本来就是界面渲染用的全量视图，直接复用：
主界面每收到一次 `Event::Queue`，调用 `hub.push_snapshot(&views)`；
Hub 内部按 100ms 节流、且只对在线客户端发送（没有客户端时零开销）。

---

## 5. 数据模型变更

### 5.1 新增 `jobs.owner`

```sql
ALTER TABLE jobs ADD COLUMN owner TEXT NOT NULL DEFAULT '';
```

`owner` 为空 = 调度中心本地提交（老数据也走这条），视为管理员所有。
服务端校验：

```rust
fn can_touch(owner: &str, requester: &str) -> bool {
    owner.is_empty() || owner == requester   // 空 = 管理员；否则必须是本人
}
```

### 5.2 任务 id 加机器后缀

现在的 id 是 `工程key::节点路径`。A、B 都提交 `sh010:/out/geo` 会撞主键，必须区分：

```
旧：sh010::/out/geo_cache
新：sh010::/out/geo_cache@GAOLE-PC
```

- 同一台机器重复提交同一节点仍然幂等（原语义保留）。
- 迁移：启动时把不含 `@` 的 id 补上 `@<本机名>`，`frames.job_id` 同步更新，
  `meta.ranges` 的 JSON key 一并改写（先读出、改 key、写回）。
- 迁移要在**一个事务里**做完，失败就回滚，不允许半改。

### 5.3 `meta` 新增

| key | 值 | 用途 |
|---|---|---|
| `server_addr` | `192.168.0.51:7878` | 操作端记住上次连的调度中心 |
| `client_mode` | `1` / 空 | 上次是不是以操作端身份退出，启动时据此决定角色 |

---

## 6. 服务端实现要点

1. **连接分流**：`Hub::serve_conn` 读到 `Hello` 后按 `role` 分支。
   - `Worker` → 走现有逻辑，一行不改。
   - `Client` → 新函数 `serve_client(stream)`：不占槽位、不进 `Pool.workers`、
     不参与调度，只收请求 + 推快照。单独维护 `Vec<ClientConn>` + 每条的 `host`。
2. **请求转指令**：客户端请求不能直接改库，要转成引擎指令，保持「唯一写者」：
   - `SubmitJobs` → 合并进现有列表 → `Cmd::SetJobs(all)` → 引擎落库并分配 `ord`
   - `CancelJobs` → 逐个 `Cmd::CancelOne(id)`
   - `RemoveJobs` → 现有 `detached` 机制（界面移除就是这么做的）
   - `QueueCtrl::Start` → `Cmd::Start`
3. **`ord` 分配**：`MAX(ord)+1`，全局递增。串行执行靠的就是这个顺序。
4. **权限**：收到 `CancelJobs`/`RemoveJobs`/`SetFrames`/`MoveJob` 时逐条校验 `owner`，
   不通过就整条拒绝并在 `Ack{ok:false, why:"不是你的任务"}` 里说明，**部分成功也要如实回报**。
5. **提交前置校验**（值得做，避免任务卡死）：
   收到 `SubmitJobs` 后检查 `hip` 是否存在（调度中心能通过共享盘看到就说明路径可用），
   不存在就 `Ack` 里标红提示「文件不可见」，但仍然入库（用户可能先建任务后放文件）。
6. **客户端掉线**：从 `clients` 里移除即可，队列不受影响（客户端不持有任何状态）。

---

## 7. 操作端实现要点

1. **角色判定**：`--client <ip:port>` 或 `meta.client_mode=1` + `meta.server_addr`。
   启动时连不上就**明确报「调度中心离线」**并保留重连（不要静默降级成本地队列，
   那会造成两套队列同时跑）。
2. **后端抽象**：把 `App` 里的 `Sender<Cmd>` 换成
   ```rust
   enum Sink { Local(Sender<Cmd>), Remote(Arc<RemoteLink>) }
   ```
   `RemoteLink` 内部持有 TCP 写端 + 请求序号，`Cmd` 逐条翻译成网络消息。
   UI 只把 `engine.send(Cmd::X)` 换成 `app.cmd(Cmd::X)`，18 处调用一次性改完。
3. **数据来源**：`ClientWelcome` / `Snapshot` → 转成 `Event::Queue(views)` 塞进同一条 mpsc，
   **现有 `rebuild_queue()` 一行不用改**。
4. **状态提示**：新增 `Event::Link { ok: bool, master: String }`，底部状态栏显示
   「调度中心 192.168.0.51:7878 · 已连接」，断线变红。
5. **分析仍在本地**：拖入 hip → 本机 hython 跑 `analyze.py` → 节点表 → 勾选 → 组装 `JobSpec` → `SubmitJobs`。
   所以操作端必须装 Houdini，但**不需要能执行任何任务**。
6. **`hython` 路径**：`JobSpec.hython` 是操作端本机路径，调度中心入库照存；
   真正执行时 worker 用 `houdini` 版本号自己找（现有 `pick_install` 机制）。
   调度中心本机执行时同样走版本匹配，不能用客户端传来的路径。
7. **禁用的 UI**：多机开关（只有调度中心能开）、设备面板的槽位调整（可以只读展示）。

---

## 8. 界面改动清单

| 位置 | 改动 |
|---|---|
| 底部状态栏 | 增加「调度中心 · 已连接 / 离线」 |
| 队列卡片 | 增加提交者标签（`来自 B 机`），自己的任务不显示 |
| 队列卡片操作 | 别人的任务上禁用「取消 / 移除」按钮（灰掉，鼠标悬停说明原因） |
| 顶栏 | 操作端模式下「开启多机」置灰 |
| 启动失败 | 连不上调度中心时的错误提示（明确显示地址 + 重试状态） |

Slint 侧只需加一个 `property <bool> remote` 和一个 `property <string> link-state`，
不必为每个控件写两套。

---

## 9. 明确不做的

| 不做 | 原因 |
|---|---|
| 共享盘上放 SQLite，多台直接读写同一个库 | 跨 SMB 的 WAL 会坏，这是踩过的坑，写在 `docs/multi-machine.md` |
| 多个调度中心互相同步队列 | 两套队列合并的冲突解决代价远大于收益 |
| 操作端缓存队列到本地库 | 会出现「两边各写一半」的分叉，这正是要避免的 |
| 给操作端分配执行能力 | 操作端不占槽位、不接 `Assign`；想干活另开 `--worker` 进程 |

---

## 10. 分阶段与验收

### P1 · 协议与服务端（~450 行）

- `Msg` 增加 `role` 与 8 条客户端消息；`JobSpecDto`
- `serve_client`：回合制请求/响应 + 快照推送
- `owner` 列 + id 迁移 + `ord` 分配
- 验收（全部写成 `src/live_tests.rs` 的真进程用例 `live_client_*`）：
  1. 真客户端子进程接入，收到 `ClientWelcome` 且 `jobs` 条数正确
  2. 提交 5 个任务 → 库里 `ord` 递增、顺序与提交顺序一致
  3. B 提交的任务，A（另一个连接）取消 → `Ack{ok:false}`
  4. 移除自己的任务 → 队列里消失、库里删除
  5. 老 worker（不带 `role`）仍能接入并跑完一块

### P2 · 操作端界面（~350 行）

- `Sink` 抽象、`RemoteLink`、`Event::Link`、状态栏
- 验收：两机手工回归（A 提交 3 个、B 提交 2 个 → 卡片顺序 = 提交顺序，
  日志依次出现「开始执行」，跑完一个自动下一个）+ 快照核对

### P3 · 细节（~300 行）

- 帧范围编辑、上移下移、提交时的文件可见性预检、断线重连拉全量
- 验收：断网 10 秒再恢复，界面自动回到已连接且队列不丢；改帧范围后 worker 只跑新范围

---

## 11. 上线步骤

1. 调度中心那台升级 exe（保留原有 `state.db`，启动自动迁移）
2. 操作端机器升级 exe，`--client 192.168.0.51:7878 --token XXX`
3. worker 可以**先不升级**（协议向后兼容），有空再升
4. 首次上线建议先在调度中心上确认：客户端提交的任务和本地提交的任务在同一个队列里、
   顺序正确、`owner` 标签正确

---

## 12. P1 落地记录（2026.2.7）

实现与上面方案的差异，以及踩到的坑。

### 12.1 实际做了什么

| 位置 | 内容 |
|---|---|
| `remote.rs` | `Role`（默认 Worker）、`JobSpecDto`、9 条客户端消息；`Hub::serve_client`；`push_snapshot` / `push_workers` + 100ms 合并广播线程；`set_cmd` 反向注入指令口 |
| `db.rs` | `jobs.owner` 列；`migrate_job_owner()` 迁移 id / frames / meta.ranges；`update_job_status()` |
| `queue.rs` | `Cmd::{SubmitJobs, CancelJobs, RemoveJobs, SetJobFrames, MoveJob}`；快照带 owner |
| `main.rs` | `job_id()` 加 `@主机名`；启动时迁移；`Event::Queue` → `push_snapshot`；`Event::Workers` → `push_workers` |
| `devtest/client_probe.py` | 最小操作端脚本（提交 / 取消 / 移除 / 看队列），手工联调和回归都用它 |

### 12.2 与方案不同的地方

1. **`PROTO` 保持 2，没有升版本。** 只给 `Hello` 加了 `#[serde(default)] role`，
   老 worker 不带这个字段就按 `Worker` 处理。**worker 机器不用升级**，
   只有调度中心和操作端要换新 exe。已用 `live_old_worker_without_role_still_joins` 守住。
2. **重复提交同 id 只记一条日志并忽略**，不会覆盖已经在跑的任务。
3. **owner 由服务端盖章**，不信客户端报文里的 `owner` 字段——否则改一行 JSON 就能冒充别人提交，
   取消权限形同虚设。
4. **客户端带来的 hython 路径按版本号重解析。** 客户端传的是它本机的
   `C:\Program Files\SideFX\...`，调度中心多半没有。`Cmd::SubmitJobs` 里若该路径不存在，
   就按 `houdini` 版本在本机 `detect_installs()` 里找；找不到就把话写进卡片
   （「本机没有 Houdini X，只能派给装了它的机器」），worker 侧仍可能跑得了。
5. **Ack 只覆盖「请求是否被接受」**，不负责「任务是否已入库」。入库结果靠快照反映——
   队列状态只有引擎一个写者，Hub 不该去猜。

### 12.3 顺手修掉的一个老 bug

`Cmd::CancelOne` / `Cmd::CancelAll` 等 8 处状态变化调 `db.save_job(.., 0, ..)`，
把 `ord` 写成了 0：取消一个任务再重启，它会跑到队列最前面。
新增 `Db::update_job_status()`（只更新 status/attempts），8 处全部改过去。

### 12.4 验证

- 单测 + 真进程 E2E **71 条全过**（新增 5 条 `live_client_*` / `live_old_worker_*`）
- 反向验证（teeth check）：把 owner 校验关掉 → 越权用例立刻红；
  把提交改成插队首 → 顺序用例立刻红
- 真界面：调度中心 `--listen 7878 --token TEST01` 起窗口，用 `client_probe.py --host PC-B`
  提交，队列里出现该任务，日志依次是「PC-B 以操作端接入 / 提交了 1 个任务 / 收到 1 个新任务，已归入对应工程分组」

### 12.5 P2 / P3 还差的

- 操作端界面：`Sink` 抽象、`--client` 启动参数、状态栏「已连接」、越权按钮置灰
- 卡片上的「来自 B 机」标签（数据已经在 `JobView.owner` 里了，只差 UI）
- 帧范围编辑 / 上下移的界面入口（协议和引擎都已就绪）
- 断线重连后重新拉全量快照（现在连上就全量推一次，断了要手动重启进程）

---

## 13. P2 / P3 落地记录（2026.2.8）

界面侧接上了协议，操作端现在是一个**能用的界面**，不是脚本。

### 13.1 实际做了什么

| 位置 | 内容 |
|---|---|
| `src/client.rs` | 新文件（约 380 行）：连接 / 退避重连 / 断线缓冲 / 快照转 `Event` / 请求上行 |
| `src/main.rs` | `App.engine` → `App.back: Backend`（`Local(Engine)` / `Net(Client)`）；20 处调用点仍然只写「意图」 |
| `src/main.rs` | `--client host:port`、`--host <名字>`（覆盖本机身份）、`--pick-project`（回归用） |
| `ui/app.slint` | 卡片加 `owner`/`mine`；别人的任务 × 与上下箭头置灰；「来自 B 机」标签；`is-client` 时藏掉并发/重试 |
| `src/remote.rs` | `Msg::SetSequential` + `Bye` 之外的两处修复（见 13.3） |
| `src/live_tests.rs` | 3 条新用例：提交进共享队列、越权被拒、主控重启后自动重连 |

### 13.2 关键设计：界面只提「意图」

`Backend::send(Cmd)` 在 `Net` 模式下把指令翻译成请求：

| 界面动作 | 本地引擎 | 操作端 |
|---|---|---|
| 勾选节点 | `SetJobs(整表)` | `SubmitJobs(增量)`，按工程归入对应分组（新工程排到队尾） |
| 取消一条 | `CancelOne` | `CancelJobs([id])`（服务端验 owner） |
| 取消全部 | `CancelAll` | 只取消**自己提交的**那些 |
| 上移 / 下移 | 本地 swap + `SetJobs` | `MoveJob(id, ±1)`，等快照回来 |
| 改帧范围 | 写本地 + `SetJobs` | `SetFrames`（只对已提交的任务） |
| 顺序 / 并行 | `SetJobSequential` | `SetSequential`（同样验 owner） |
| 开始 / 暂停 / 重跑 | 引擎指令 | `QueueCtrl{start,pause,restart}` |
| 并发 / 重试 / 设备槽位 / 开多机 | 本地引擎 | **不支持**：界面已藏 / 点不动 |

操作端的 `App.jobs` 永远是空的——队列的唯一真源是对端快照。这一条守住了，
就不会出现「本地改一半、远端改一半」的分叉。

### 13.3 三个真 bug（都是这轮才暴露的）

1. **关多机后操作端显示「已连接」**：`Hub::stop` 只断 worker，`clients` 只 clear 不 shutdown。
   操作端以为连着，提交进去的请求进黑洞。现在连 `ClientConn` 也 shutdown。
2. **关了多机再也开不起来（端口 TIME_WAIT）**：`stop` 是主控主动关连接，7878 会在
   TIME_WAIT 里挂几分钟（Windows 默认 240 秒），`TcpListener::bind` 直接 `AddrInUse`。
   而 std 建监听 socket 时带 `SO_EXCLUSIVEADDRUSE`，事后再设 `SO_REUSEADDR` 会被拒
   （WSAEACCES，试过）。最终 `Hub` 改用 `socket2` 从头建 socket 并带 `reuse_address`，
   外加把 listener 在关闭时「寄存」到静态变量里，同进程开-关-开零延迟。
3. **快照链路依赖 UI**：`Event::Queue` → `hub.push_snapshot()` 是 main.rs 的事件泵做的，
   引擎自己不推。测试里少了这一环，操作端永远看到空队列。生产没问题，但这是个
   隐性耦合，已在测试的 `scheduler()` 里显式补上并注明原因。

### 13.4 验证

- `cargo test` **74 条全过，连跑 4 轮无抖动**（新增 3 条 `live_client_link_*`）
- 反向验证（teeth check）：
  - 去掉 `Hub::stop` 里的客户端 shutdown → 「调度中心关了，操作端还以为连着」立刻红
  - 同时关掉两处 owner 校验 → 「B 越权取消 A 的任务，服务端没有拒绝」立刻红
    （注意：owner 有两处实现——`owned_by` 管帧范围/移动，`split_by_owner` 管取消/移除。
    只关一处测不出来，改这块要两处一起看）
- 真窗口（调度中心 + 操作端各一个进程，同一个库目录）：
  - 操作端顶栏 `↔ 127.0.0.1:7878（A） · 待执行 · 3 排队`，并发/重试已隐藏
  - QUEUE 里 A 机的任务带「来自 A 机」标签，▲▼× 明显变淡
  - 操作端勾选节点 → 调度中心日志 `收到 1 个新任务，已归入对应工程分组`
  - 操作端点「开始」→ 调度中心 `PC-B 点了「start」` 并按序开跑
  - 调度中心关掉 → 操作端状态栏 `未连接调度中心（调度中心关掉了连接）`，退避 1→2→4→5 秒重连

### 13.5 现在仍然不支持的

- **断线期间的本地改动**：断线时提交会压在缓冲里，重连后补发；但如果断得久、
  对端把那些任务跑完了，补发的提交会再排一次。没有做「断线期间禁写」。
- **操作端看不到设备槽位的实时调整**：能看（快照里带 workers），但改不了（服务端不认）。
- **同一台机器两个 GUI 实例**：仍然不支持，`state.db` 会被两边同时写。
- **严格的「A 跑完才跑 B」在并发 >1 时**：并发是调度中心的参数，>1 时队头多个任务会交错。
  要严格串行，调度中心的并发必须保持 1。
