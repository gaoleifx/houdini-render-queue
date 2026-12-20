// release 构建使用 Windows 图形子系统，双击运行不再弹出黑色控制台窗口；
// debug 构建仍保留控制台，方便查看 eprintln 调试日志。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod analyze;
mod client;
mod db;
mod fonts;
mod frames;
mod houdini;
mod model;
mod natsort;
mod pyproc;
mod queue;
mod remote;
mod snap;
mod windrop;

/// 真进程联调用例（起真的 worker 子进程，不需要装 Houdini）
#[cfg(test)]
mod live_tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{Model, ModelRc, VecModel};
use walkdir::WalkDir;

use db::Db;
use frames::{FrameErr, FrameSet};
use model::*;
use queue::{Cmd, Engine};


// ───────────────────────── 应用状态 ─────────────────────────

/// 界面的下家：要么是本机的引擎，要么是别处的调度中心。
///
/// 做这层抽象不是为了「将来好扩展」，是因为操作端根本不该有引擎——
/// 队列的写者只有一个（调度中心），操作端连库都不碰。界面只需要
/// 「提交/取消/开始」这些**意图**，怎么落地由后端决定。
#[derive(Clone)]
enum Backend {
    /// 本机既当界面又当引擎（默认形态，行为与以前完全一致）
    Local(Engine),
    /// 操作端：所有写操作都是请求，排队与执行都在对端
    Net(Arc<client::Client>),
}

impl Backend {
    fn send(&self, cmd: Cmd) {
        let Backend::Net(c) = self else {
            if let Backend::Local(e) = self {
                e.send(cmd);
            }
            return;
        };
        // 操作端只发「意图」，不发状态。下面这些在一主多从里是调度中心的私事，
        // 操作端没有引擎也没有 worker 池，静默忽略比报错更合理（界面已置灰）
        match cmd {
            Cmd::Start => c.queue_ctrl("start"),
            Cmd::Pause => c.queue_ctrl("pause"),
            Cmd::RestartAll => c.queue_ctrl("restart"),
            // 取消全部：只取消本机提交的。别人的任务不该被一个操作端点掉
            Cmd::CancelAll => c.cancel_all_mine(),
            Cmd::CancelOne(id) => c.cancel(vec![id]),
            Cmd::CancelJobs(ids) => c.cancel(ids),
            Cmd::RemoveJobs(ids) => c.remove(ids),
            Cmd::SubmitJobs(specs) => c.submit(&specs),
            Cmd::SetJobFrames(id, f) => c.set_frames(id, f),
            Cmd::MoveJob(id, d) => c.move_job(id, d),
            Cmd::SetJobSequential(id, b) => c.set_sequential(id, b),
            // 整表替换是「界面对自己那台引擎」的同步方式。操作端下
            // app.jobs 永远是空的，入队/出队都直接走 SubmitJobs / RemoveJobs
            Cmd::SetJobs(_) => {}
            Cmd::SetConcurrency(_)
            | Cmd::SetRetries(_)
            | Cmd::AttachHub(..)
            | Cmd::DetachHub
            | Cmd::RefreshWorkers
            | Cmd::WorkerSlots(..)
            | Cmd::WorkerPause(..)
            // 操作端的本机算力由 LocalWorker 那条 worker 连接表达，不经过引擎
            | Cmd::SetLocalJoin(_)
            | Cmd::Shutdown => {}
        }
    }

    fn is_client(&self) -> bool {
        matches!(self, Backend::Net(_))
    }

    fn client(&self) -> Option<&Arc<client::Client>> {
        match self {
            Backend::Net(c) => Some(c),
            Backend::Local(_) => None,
        }
    }

    /// 「这台机器是不是任务的主人」。本机引擎模式下一切都归自己管。
    fn mine(&self, owner: &str) -> bool {
        match self {
            Backend::Local(_) => true,
            // 老数据 owner 是空串（没有这个字段的年代存的），只有调度中心能动
            Backend::Net(c) => !owner.is_empty() && owner == c.me(),
        }
    }
}

/// 操作端的连接状态。界面只用它决定状态栏文案与几个按钮的可用性。
#[derive(Clone, Default)]
struct LinkState {
    connected: bool,
    peer: String,
    why: String,
}

/// 工程卡片的拖动排序进行态。
///
/// 和执行区同一套：拖动期间**列表顺序冻结**，被按住的那张由界面末尾的幽灵层
/// 跟着指针走，其余行按累计位移连续让位。真正的搬动只发生一次：松手时。
///
/// `from` 是按下时那张卡的行（整个拖动过程不变，作为位移原点，也是幽灵层的数据来源）；
/// `target` 只决定松手落点（跨过半程才变）；`delta` 是每帧的累计位移，用来算连续偏移，
/// 也让拖动中其他原因触发的重建能复原当前画面；`total` 是按下时的工程数
/// （条数一变就说明卡片组件会被重建，那只手再也收不到 up，得主动收尾）。
struct ProjDrag {
    from: usize,
    target: usize,
    total: usize,
    /// 指针相对按下点的累计位移（像素）。拖动中每帧更新，让位几何按它连续算；
    /// 中途有别的重建（解析状态刷新）时也要靠它复原当前让位，不能只活在界面属性里
    delta: f32,
}

/// 执行区卡片拖动排序的进行态。
///
/// 拖动期间**列表顺序冻结**：被按住的那张由界面末尾的幽灵层跟着鼠标走，
/// 其余行按 `delta` 连续让位，`target` 只负责「松手该落到第几行」。
/// 这么设计是因为 Slint 没有 translate、布局位置也没法补间——实时换数据只能硬跳，
/// 而且拖动中一旦换位，被按住那个组件里装的会变成邻居的数据，显示的内容对不上。
///
/// `id` 是身份（列表不换位时下标也稳，但操作端要靠 id 发指令）；
/// `from` 是按下时的行，整个拖动过程不变，作为位移原点；`target` 是松手后的落位；
/// `delta` 是带上自动滚动量的累计位移，连续让位每帧都按它算。
struct TaskDrag {
    id: String,
    from: usize,
    target: usize,
    /// 按下时的队列条数。拖动中条数一变就说明卡片组件会被重建（那只手再也收不到
    /// up 事件），得主动把拖动收尾——见 Event::Queue 里那段
    total: usize,
    /// 指针累计位移（像素，已含边缘自动滚动的量）。让位按它连续算，
    /// 队列进度回推触发 rebuild_queue 时也要据此还原，不然会弹回未让位的样子
    delta: f32,
}

struct App {
    projects: Vec<Project>,
    /// 当前中栏展示的节点索引 (项目下标, 节点下标)
    visible: Vec<(usize, usize)>,
    /// 节点表的模型本身（界面共用这一份）：勾选只改对应行，不重建整个列表
    node_rows: Rc<VecModel<OutNode>>,
    /// 左栏工程卡片的模型本身。拖动排序时按行就地改写：换 model 会销毁
    /// 正在被拖的那张卡片，拖动当场断掉（后续 move/up 都收不到）
    shot_rows: Rc<VecModel<Shot>>,
    /// 工程拖动排序的进行态；`None` = 没在拖
    proj_drag: Option<ProjDrag>,
    /// 执行区卡片拖动排序的进行态；`None` = 没在拖
    task_drag: Option<TaskDrag>,
    /// 执行区的任务定义（顺序即执行顺序）
    jobs: Vec<JobSpec>,
    /// 引擎回推的任务快照
    views: Vec<JobView>,
    /// 最近一次设备快照（Hub 推的 worker 列表）。设备面板刷新时要用它重拼，
    /// 否则改「本机加入渲染队列」之后本机那一行还停在旧文案上。
    workers: Vec<remote::WorkerView>,
    /// 已入队节点：job_id -> 状态
    queued: HashMap<String, JobStatus>,
    /// 节点帧范围覆盖：job_id -> 帧集合（可以是 1052,1055,1065-1070 这种不连续帧）
    ranges: HashMap<String, FrameSet>,
    /// 正在编辑但还没提交的帧范围草稿 (行下标, 文本)：
    /// 打字过程中只记在这里，不写库、不写 ranges，回车/失焦才提交
    draft: Option<(usize, String)>,
    /// 上一次报过的帧范围错误：同样的错误连着来（回车后又失焦）只记一条
    last_range_err: Option<(String, std::time::Instant)>,
    search: String,
    filter: i32,
    only_unadded: bool,
    /// 执行区是否显示 hip 分组标题行。状态留在 Rust 侧：回调里直接翻转这个字段，
    /// 不去读界面属性（读回来的值不可靠时，会出现「只能关、不能开」的单向开关）。
    queue_grouped: bool,
    log: Vec<String>,
    log_dirty: bool,
    installs: Vec<houdini::HoudiniInstall>,
    hud_index: usize,
    concurrency: usize,
    retries: u32,
    last_sig: String,
    drag_hover: bool,
    back: Backend,
    /// 多机 Hub。开着的时候队列快照要顺手推给操作端。
    multi: Rc<RefCell<Option<Arc<remote::Hub>>>>,
    /// 「本机加入渲染队列」开关。只决定本机是否贡献算力，与「能不能提交任务」无关。
    join_pool: bool,
    /// 操作端模式下由这个开关起出来的那条 worker 连接（调度中心/单机用不到）。
    ///
    /// 为什么操作端要单独起一条连接：它的 `Backend::Net` 没有引擎，本地就没有
    /// 执行能力；让它以 worker 身份连同一个主控，派活/回报/掉线退回全走现成链路。
    local_worker: Rc<RefCell<Option<remote::LocalWorker>>>,
    /// 操作端要连的调度中心地址（起本机 worker 时复用同一个）。
    peer_addr: Option<String>,
    /// 操作端与调度中心的连接状态（本地模式下恒为「不适用」）
    link: LinkState,
    /// 操作端攒着待提交的任务：勾一批节点只发一个请求，别一个节点一条 TCP 消息
    submit_buf: Vec<JobSpec>,
    ui_db: Db,
    evt_tx: mpsc::Sender<Event>,
    autorun: bool,
}

/// 任务 id = `工程key::节点路径@主机名`。
///
/// 带主机名是给多操作端用的：两台机器各自提交同一工程里的同名节点，
/// 不带的话会在 `jobs.id` 主键上撞车，谁后提交谁覆盖。
/// 同一台机器重复提交同一节点仍然幂等（id 一样）。
fn job_id(key: &str, node: &str) -> String {
    format!("{key}::{node}@{}", my_host())
}

/// 本机在队列里的「身份」。默认取主机名，`--host` 可以覆盖。
///
/// 覆盖不是给强迫症准备的：同一台机器上开两个操作端做回归、
/// 或者几台机器出厂主机名撞成一样的 `DESKTOP-4F2K9A` 时，得能手动分开。
fn my_host() -> String {
    arg_value("--host").unwrap_or_else(remote::host_of_me)
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n).collect();
        format!("{t}…")
    }
}

fn push_log(app: &mut App, line: String) {
    eprintln!("{line}");
    app.log.push(line);
    if app.log.len() > 4000 {
        let d = app.log.len() - 4000;
        app.log.drain(0..d);
    }
    app.log_dirty = true;
}

fn flush_log(ui: &AppWindow, app: &mut App) {
    if !app.log_dirty {
        return;
    }
    app.log_dirty = false;
    let start = app.log.len().saturating_sub(1500);
    ui.set_log_text(app.log[start..].join("\n").into());
}

// ───────────────────────── 模型刷新 ─────────────────────────

/// 设备面板的列表：本机一行 + 所有已接入的 worker。
///
/// 本机那一行不来自 Hub（Hub 只装对端），得单独拼出来。**每次都要重拼**：
/// 「本机加入渲染队列」一关，这一行要立刻从「本地」变「未参与」——
/// 不然面板顶部写着「未加入」、列表里还写着「本地 1 槽」，自相矛盾。
fn rebuild_devices(ui: &AppWindow, app: &App) {
    let views = &app.workers;
    let online = views.iter().filter(|v| v.online).count();
    // 顶栏显示「设备 N」：N 含本机自己
    ui.set_device_label(format!("设备 {}", online + 1).into());
    let me = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "本机".into());
    let local_ver = app
        .installs
        .first()
        .map(|i| i.version.clone())
        .unwrap_or_default();
    let mut list: Vec<Device> = Vec::with_capacity(views.len() + 1);
    list.push(Device {
        id: 0,
        host: format!("{me}（本机）").into(),
        state: if app.join_pool { "本地" } else { "未参与" }.into(),
        slots: format!("{} 槽", app.concurrency).into(),
        n_slots: app.concurrency as i32,
        houdini: local_ver.into(),
        job: "".into(),
        // 5 = 本机（中性绿），4 = 停用（黄）：未参与渲染时用后者，一眼看得出没出力
        tone: if app.join_pool { 5 } else { 4 },
        paused: false,
        can_edit: false,
    });
    for v in views.iter() {
        list.push(Device {
            id: v.id as i32,
            host: v.host.clone().into(),
            state: if !v.online {
                "离线".into()
            } else if v.paused {
                "停用".into()
            } else {
                format!("{}/{}", v.busy, v.slots).into()
            },
            slots: format!("{} 槽", v.slots).into(),
            n_slots: v.slots as i32,
            houdini: v.houdini.clone().into(),
            job: if v.online && !v.chunk.is_empty() {
                format!("{}  [{}]", short_job(&v.job), v.chunk).into()
            } else if v.online && v.paused {
                "不接新活".into()
            } else if v.online {
                "空闲".into()
            } else {
                "".into()
            },
            tone: if !v.online {
                0
            } else if v.paused {
                4
            } else {
                2
            },
            paused: v.paused,
            can_edit: v.online,
        });
    }
    ui.set_devices(ModelRc::new(VecModel::from(list)));
}

/// 左栏工程卡的行高：三行文字（名字 12px、副行 10px、meta 10px）+ 上下各 4px 内边距。
///
/// 和执行区 `queue_row_h()` 同一个思路——行高必须是**能算出来的定值**，否则画布的
/// 绝对几何没法排。卡片内容比行高矮时靠 `alignment: center` 吃掉余量，所以这里
/// 宁可给得宽松一点，也不能少给（少了文字会被裁）。
fn shot_row_h(scale: f32) -> f32 {
    (SHOT_H_BASE * scale + 8.0).max(SHOT_H_MIN)
}

/// 每行的 y 与画布总高。工程列表没有分组标题，就是「行高 + 间隙」的等差。
fn shot_geom(n: usize, row_h: f32) -> (Vec<f32>, f32) {
    let ys: Vec<f32> = (0..n).map(|i| i as f32 * (row_h + SHOT_GAP)).collect();
    let total = if n == 0 {
        0.0
    } else {
        n as f32 * (row_h + SHOT_GAP) - SHOT_GAP
    };
    (ys, total)
}

/// 一张工程卡的行数据。`y` / `h` 是它在项目画布里的绝对位置，由 `shot_geom()`
/// 算好传进来——界面不再靠布局流排卡片，拖动让位全靠这两个值。
fn shot_of(p: &Project, y: f32, h: f32) -> Shot {
    let mut tone = 2;
    let mut sub = p.file_name();
    let mut meta = String::new();
    if p.loading {
        tone = 1;
        meta = "解析中…".into();
    } else if let Some(e) = &p.error {
        // 错误信息可能带多行 hython 输出，左栏只取第一行
        tone = 3;
        meta = truncate(e.lines().next().unwrap_or(""), 40);
    } else {
        let caches = p.nodes.iter().filter(|n| n.cat() == Category::Cache).count();
        let renders = p.nodes.len() - caches;
        // 自动识别到的制作版本与实际使用版本不一致时，把两者都写出来
        let vtxt = match &p.auto_version {
            Some(v) if p.pinned && !v.eq_ignore_ascii_case(&p.houdini) => {
                format!("v{v} → {}", p.houdini)
            }
            Some(v) => format!("v{v}"),
            None => format!("v{}", p.houdini),
        };
        meta = format!("{vtxt} · 缓存{caches} 渲染{renders}");
    }
    if sub.is_empty() {
        sub = p.shot.clone();
    }
    Shot {
        name: p.shot.clone().into(),
        sub: sub.into(),
        meta: meta.into(),
        tone,
        hip_tone: p.hip_tone,
        y,
        h,
    }
}

fn rebuild_shots(ui: &AppWindow, app: &mut App) {
    let n = app.projects.len();
    let model = &app.shot_rows;
    let drag = app
        .proj_drag
        .as_ref()
        .filter(|d| model.row_count() == n && d.total == n && d.from < n && d.target < n);
    let row_h = shot_row_h(font_scale(ui));
    let (base, total) = shot_geom(n, row_h);
    // 拖动中不做「预览重排」：数据行始终留在原位，让位完全由 y 的连续偏移表达。
    // 这样每移动一像素，下面的卡就同步收一像素，不会等到跨过落点阈值才跳一格。
    // 被拖那一行不参与偏移：它的 y 必须冻住，否则 TouchArea 的 mouse-y 会自己喂自己。
    let (ys, gap) = match drag {
        Some(d) => {
            let step = row_h + SHOT_GAP;
            let ys = drag_follow_ys(&base, d.from, d.delta, step, 0, n.saturating_sub(1));
            (ys, base.get(d.target).copied().unwrap_or(0.0))
        }
        None => (base.clone(), 0.0),
    };
    if model.row_count() == n {
        for i in 0..n {
            if drag.is_some_and(|d| d.from == i) {
                continue;
            }
            model.set_row_data(i, shot_of(&app.projects[i], ys[i], row_h));
        }
    } else {
        // 行数变了才换模型的内容：条数不变时只改行（set_row_data），
        // 换成新模型会让所有卡片组件重建，正被按住那一张当场没了、后续事件全丢
        let rows: Vec<Shot> = (0..n)
            .map(|i| shot_of(&app.projects[i], ys[i], row_h))
            .collect();
        model.set_vec(rows);
        // 行数变化时才（重新）把模型交给界面。这条路径只在「首次填充 / 增删工程」时走到，
        // 那时组件本来就要重建；拖动中条数变了会被下面那段收尾清掉
        ui.set_shots(ModelRc::from(model.clone()));
    }
    ui.set_shot_row_h(row_h);
    ui.set_shot_total_h(total);
    ui.set_shot_gap_y(gap);
    ui.set_project_count(n.to_string().into());

    // 拖动中工程数变了（新增/删除）：卡片组件会被整体重建，那只手再也收不到 up，
    // 不主动收尾就一直停在「抬起」态、还空着一行
    if app.proj_drag.as_ref().is_some_and(|d| d.total != n) {
        app.proj_drag = None;
        ui.set_drag_shot(-1);
        ui.set_shot_drag_dy(0.0);
        ui.set_shot_gap_y(0.0);
    }
}

/// 拖动中每帧只改 y：行内容和分组归属都没变，没必要重建整行数据。
/// 这是「1:1 跟手」的开销控制点——鼠标事件频率高，整表拼字符串会明显拖慢。
fn apply_shot_follow(ui: &AppWindow, app: &App) {
    let Some(d) = app.proj_drag.as_ref() else { return };
    let n = app.projects.len();
    let model = &app.shot_rows;
    if model.row_count() != n || d.from >= n {
        return;
    }
    let row_h = shot_row_h(font_scale(ui));
    let (base, _) = shot_geom(n, row_h);
    let ys = drag_follow_ys(&base, d.from, d.delta, row_h + SHOT_GAP, 0, n - 1);
    ui.set_shot_gap_y(base.get(d.target).copied().unwrap_or(0.0));
    for i in 0..n {
        if i == d.from {
            continue;
        }
        let Some(mut row) = model.row_data(i) else { continue };
        if (row.y - ys[i]).abs() > 0.01 {
            row.y = ys[i];
            model.set_row_data(i, row);
        }
    }
}

/// 把当前工程顺序写进 meta。用 key 列表而不是给 projects 加列：
/// 老库零迁移，新增的工程自然排到末尾（apply_project_order 里找不到就放最后）。
fn save_project_order(app: &App) {
    let keys: Vec<&str> = app.projects.iter().map(|p| p.key.as_str()).collect();
    let json = serde_json::to_string(&keys).unwrap_or_default();
    app.ui_db.set_meta("project_order", &json);
}

/// 启动时按保存的顺序重排工程。缺失 key（后来新增）排到末尾，
/// meta 里已不存在的 key（后来删除）直接忽略。
fn apply_project_order(db: &Db, projects: &mut Vec<Project>) {
    let Some(raw) = db.get_meta("project_order") else {
        return;
    };
    let Ok(order) = serde_json::from_str::<Vec<String>>(&raw) else {
        return;
    };
    sort_projects_by_order(&order, projects);
}

fn sort_projects_by_order(order: &[String], projects: &mut Vec<Project>) {
    let pos: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    projects.sort_by_key(|p| pos.get(p.key.as_str()).copied().unwrap_or(usize::MAX));
}

/// 版本下拉的候选项：第一项是「自动」（跟随 hip 里记录的制作版本），
/// 后面依次是本机安装的各个 Houdini。返回 (候选项, 当前选中下标)。
fn version_options(app: &App, p: &Project) -> (Vec<slint::SharedString>, i32) {
    // 「自动」显示 hip 的制作版本；读不到就显示会实际使用的默认版本。
    // 同系列补丁号差异不在这里展开（日志里有），免得下拉文字被截断。
    let shown = p.auto_version.clone().unwrap_or_else(|| p.houdini.clone());
    let mut opts: Vec<slint::SharedString> = vec![format!("自动 · {shown}").into()];
    opts.extend(app.installs.iter().map(|i| slint::SharedString::from(i.version.clone())));
    let idx = if p.pinned {
        app.installs
            .iter()
            .position(|i| i.version == p.houdini)
            .map(|i| i as i32 + 1)
            .unwrap_or(0)
    } else {
        0
    };
    (opts, idx)
}

/// 依据 hip 的制作版本挑本机安装：优先完全一致 → 同主次版本 → 默认版本。
fn resolve_install(
    installs: &[houdini::HoudiniInstall],
    default_idx: usize,
    auto: Option<&str>,
) -> (Option<usize>, &'static str) {
    let d = default_idx.min(installs.len().saturating_sub(1));
    if let Some(v) = auto {
        if let Some(i) = houdini::match_install(installs, v) {
            let how = if installs[i].version == v {
                "版本一致"
            } else {
                "同系列"
            };
            return (Some(i), how);
        }
        if installs.is_empty() {
            return (None, "本机没有可用的 Houdini");
        }
        return (Some(d), "本机未安装该版本，改用默认");
    }
    if installs.is_empty() {
        (None, "hip 里没有版本记录，且本机没有可用 Houdini")
    } else {
        (Some(d), "hip 里没有版本记录，用默认")
    }
}

/// 单个节点在当前筛选/入队状态下的列表行；不满足筛选条件时返回 None。
/// needle 是已小写化的搜索词，循环里不要重复 to_lowercase。
fn node_row(app: &App, needle: &str, pi: usize, ni: usize) -> Option<OutNode> {
    let project = app.projects.get(pi)?;
    let n = project.nodes.get(ni)?;
    let cat = n.cat();
    if app.filter == 1 && cat != Category::Cache {
        return None;
    }
    if app.filter == 2 && cat != Category::Render {
        return None;
    }
    if !needle.is_empty() {
        let hay = format!(
            "{} {} {}",
            n.path,
            n.ntype,
            n.output.clone().unwrap_or_default()
        )
        .to_lowercase();
        if !hay.contains(needle) {
            return None;
        }
    }
    let id = job_id(&project.key, &n.path);
    let status = app.queued.get(&id).copied();
    if app.only_unadded && status.is_some() {
        return None;
    }
    let fr = app
        .ranges
        .get(&id)
        .cloned()
        .unwrap_or_else(|| default_range(project, n));
    Some(OutNode {
        checked: status.is_some(),
        path: n.path.clone().into(),
        ntype: n.ntype.clone().into(),
        category: cat.label().into(),
        output: n
            .output
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "—".into())
            .into(),
        range: fr.label().into(),
        status: status.map(|s| s.label()).unwrap_or("未加入").into(),
        tone: status.map(|s| s.tone()).unwrap_or(0),
    })
}

/// 只改状态真变了的那几行：勾选 / 队列回推时不要再重建整张表
fn refresh_row(app: &App, idx: usize) {
    let Some(&(pi, ni)) = app.visible.get(idx) else {
        return;
    };
    let needle = app.search.to_lowercase();
    let Some(row) = node_row(app, &needle, pi, ni) else {
        return;
    };
    let same = app
        .node_rows
        .row_data(idx)
        .map(|cur| {
            cur.checked == row.checked
                && cur.status == row.status
                && cur.tone == row.tone
                && cur.range == row.range
        })
        .unwrap_or(false);
    if !same {
        app.node_rows.set_row_data(idx, row);
    }
}

/// 队列状态变化后逐行对齐（行的集合不变时用这个，别整表重建）
fn refresh_rows(app: &App) {
    let needle = app.search.to_lowercase();
    for idx in 0..app.visible.len() {
        let Some(&(pi, ni)) = app.visible.get(idx) else {
            continue;
        };
        let Some(row) = node_row(app, &needle, pi, ni) else {
            continue;
        };
        let same = app
            .node_rows
            .row_data(idx)
            .map(|cur| {
                cur.checked == row.checked
                    && cur.status == row.status
                    && cur.tone == row.tone
                    && cur.range == row.range
            })
            .unwrap_or(false);
        if !same {
            app.node_rows.set_row_data(idx, row);
        }
    }
}

fn rebuild_nodes(ui: &AppWindow, app: &mut App) {
    // 整表重建会换掉所有行实例：草稿里的行下标立刻失效，直接丢弃（别把脏值提交到别的行）
    app.draft = None;
    ui.set_range_invalid(-1);
    let cur = (ui.get_current_shot().max(0) as usize).min(app.projects.len().saturating_sub(1));
    app.visible.clear();

    let Some(project) = app.projects.get(cur).cloned() else {
        app.node_rows.set_vec(Vec::<OutNode>::new());
        ui.set_shot_title("输出节点".into());
        ui.set_node_empty_hint("还没有导入工程".into());
        ui.set_status_hip("".into());
        ui.set_status_meta("".into());
        ui.set_version_options(ModelRc::new(VecModel::from(
            Vec::<slint::SharedString>::new(),
        )));
        return;
    };

    // 每个 hip 一个版本下拉：默认「自动」，跟随 hip 里记录的制作版本
    let (ver_opts, ver_idx) = version_options(app, &project);
    ui.set_version_options(ModelRc::new(VecModel::from(ver_opts)));
    ui.set_version_index(ver_idx);
    ui.set_version_pinned(project.pinned);

    let needle = app.search.to_lowercase();
    let mut rows: Vec<OutNode> = Vec::new();
    let mut hits: Vec<(usize, OutNode)> = Vec::new();
    for ni in 0..project.nodes.len() {
        if let Some(row) = node_row(app, &needle, cur, ni) {
            hits.push((ni, row));
        }
    }
    for (ni, row) in hits {
        app.visible.push((cur, ni));
        rows.push(row);
    }

    let title = if project.loading {
        format!("{} · 正在解析…", project.shot)
    } else {
        format!("{} · 输出节点 {}", project.shot, project.nodes.len())
    };
    ui.set_shot_title(title.into());
    app.node_rows.set_vec(rows);

    // 底部状态栏：完整 hip 路径 + 版本/节点统计
    let caches = project
        .nodes
        .iter()
        .filter(|n| n.cat() == Category::Cache)
        .count();
    let meta = if project.loading {
        format!("v{} · 解析中…", project.houdini)
    } else {
        format!(
            "v{} · 节点 {}（缓存 {} / 渲染 {}）",
            project.houdini,
            project.nodes.len(),
            caches,
            project.nodes.len() - caches
        )
    };
    ui.set_status_hip(display_path(&project.hip).into());
    ui.set_status_meta(meta.into());
    let hint: String = if project.loading {
        "正在用 hython 解析工程，请稍候…".into()
    } else if let Some(e) = &project.error {
        format!(
            "解析失败：{}\n\n可以点上方「重新解析」重试，详细输出见下方日志",
            e.lines().next().unwrap_or("")
        )
    } else if project.nodes.is_empty() {
        "工程里没有找到可输出的缓存或渲染节点".into()
    } else {
        "没有符合筛选条件的节点".into()
    };
    ui.set_node_empty_hint(hint.into());
}

/// 设备面板里显示的任务名：job id 是「工程 key:节点路径」，只留最后的节点名。
fn short_job(id: &str) -> String {
    id.rsplit(':')
        .next()
        .unwrap_or(id)
        .rsplit('/')
        .next()
        .unwrap_or(id)
        .to_string()
}

/// `me` 是操作端自己的主机名：`None` 表示本机就是调度中心，一切任务都归自己管。
/// `group` 是 (本组首张, 组名, 本组任务数)，只有首张才显示标题行。
fn qtask_of(
    v: &JobView,
    me: Option<&str>,
    group: (bool, String, usize),
    y: f32,
    h: f32,
    hip_tone: i32,
) -> QTask {
    let mine = match me {
        None => true,
        // 老数据 owner 是空串（没有这个字段的年代存的），只有调度中心能动
        Some(h) => !v.owner.is_empty() && v.owner == h,
    };
    let (first, gname, gcount) = group;
    QTask {
        nid: v.id.clone().into(),
        title: v.title.clone().into(),
        shot: v.shot.clone().into(),
        category: v.category.clone().into(),
        range: v.range.clone().into(),
        status: v.status.clone().into(),
        progress: v.progress,
        frames: v.frames.clone().into(),
        tone: v.tone,
        host: v.host.clone().into(),
        seq: v.sequential,
        owner: v.owner.clone().into(),
        mine,
        hip_tone,
        group_first: first,
        group_name: gname.into(),
        group_count: if first {
            format!("· {gcount} 个任务")
        } else {
            String::new()
        }
        .into(),
        // 行在画布里的位置：拖动让位全靠它，界面直接拿来当 y 用
        y,
        h,
    }
}

/// 任务 id 是 `工程key::节点路径@主机名`，取回工程 key（也就是 hip 的完整路径）。
fn project_key_of(job_id: &str) -> &str {
    job_id.split("::").next().unwrap_or(job_id)
}

/// 状态栏显示的路径：Windows 的反斜杠统一成正斜杠。
///
/// 只影响显示，不碰磁盘上的真实路径（`project.hip` 仍是 `PathBuf` 原样）。
/// 正斜杠在窄状态栏里更省横向空间，读起来也不会有「一堆斜杠斜向不同」的噪点。
fn display_path(p: &std::path::Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// 操作端没有工程列表时的兜底色槽范围：宽色环里按哈希取一格，实际颜色由界面按
/// 黄金角展开，同一个 hip 始终同一色（主机端则用工程自己的互不重复色槽）。
const HIP_HASH_SLOTS: u64 = 360;

/// 兜底色槽：按 key 哈希，不引依赖的 FNV-1a
fn hip_slot_hash(key: &str) -> i32 {
    // FNV-1a：够短、分布均匀，不引依赖
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    (h % HIP_HASH_SLOTS) as i32
}

/// 任务所属工程的身份色槽：工程列表里有就用工程自己的（和左栏方块同色），
/// 操作端没有工程列表，退回哈希槽。
fn hip_tone_of(app: &App, key: &str) -> i32 {
    app.projects
        .iter()
        .find(|p| p.key == key)
        .map(|p| p.hip_tone)
        .unwrap_or_else(|| hip_slot_hash(key))
}

/// 下一个空闲色槽：新工程拿当前没被占用的最小槽，保证项目区方块颜色互不重复。
fn next_free_hip_tone(projects: &[Project]) -> i32 {
    let mut tone = 0;
    while projects.iter().any(|p| p.hip_tone == tone) {
        tone += 1;
    }
    tone
}

/// 读库/老数据里所有工程的色槽可能都是 0：按列表顺序重排成互不重复的槽。
/// 已经有唯一值的工程保持原槽不变（启动后颜色稳定）。
fn ensure_unique_hip_tones(projects: &mut [Project]) {
    let mut used: Vec<i32> = Vec::new();
    for p in projects.iter_mut() {
        if p.hip_tone < 0 || used.contains(&p.hip_tone) {
            let mut tone = 0;
            while used.contains(&tone) {
                tone += 1;
            }
            p.hip_tone = tone;
        }
        used.push(p.hip_tone);
    }
}

/// 分组标题用的 hip 名：工程 key 的文件名去扩展名。
/// 操作端没有工程列表（队列只来自对端快照），所以不能靠 project 查，只能从 job id 里取。
fn hip_label_of(job_id: &str, fallback: &str) -> String {
    let key = project_key_of(job_id);
    let stem = std::path::Path::new(key)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if stem.is_empty() {
        fallback.to_string()
    } else {
        stem
    }
}

/// 把「按工程排好序」的 key 序列切成连续组，返回每行的 (是否组首, 组内任务数)。
///
/// 只认**相邻**的同一个 key：队列允许手动上下移任务，移开之后就不再算同组，
/// 这里不做「按 key 归并」，否则显示顺序和实际执行顺序会对不上。
fn group_split(keys: &[&str]) -> Vec<(bool, usize)> {
    let mut out = vec![(false, 0usize); keys.len()];
    let mut i = 0;
    while i < keys.len() {
        let mut j = i + 1;
        while j < keys.len() && keys[j] == keys[i] {
            j += 1;
        }
        out[i] = (true, j - i);
        i = j;
    }
    out
}


// ───────────────────────── 队列行几何 ─────────────────────────
// 队列从「布局流排卡片」改成了「绝对定位画布」：拖动时别的卡要让位、抬起的那张
// 要浮在所有行之上，这两件事都要求界面随时知道每一行的像素位置。
// 位置只在这里算一处——界面直接拿走 queue-row-h / queue-total-h / drag-gap-y，
// 自己不再推位置（两处各算一套的话，差一两像素就露馅：卡片压住下一张）。

/// 行高基数。乘字号倍率但不低于 50px；取 45 是为了让默认 1.15 档算出 51.75px，
/// 与改版前卡片实际的 50~52px 基本一致，不至于一升级整列就变胖
const ROW_H_BASE: f32 = 45.0;
const ROW_H_MIN: f32 = 50.0;
/// 卡片之间的间隙，与界面里画布的排布同值
const ROW_GAP: f32 = 5.0;
/// 分组标题行高度：界面上是卡片头顶那个负数 y 的子元素
const HEADER_H: f32 = 23.0;

/// 左栏工程卡的行高基准。三行文字（12/10/10，行高约 1.4 倍）撑起来约 46px，
/// 再给上下各 4px 内边距，乘字号倍率后留一点余量
const SHOT_H_BASE: f32 = 46.0;
const SHOT_H_MIN: f32 = 46.0;
/// 工程卡之间的间隙（比执行区紧，左栏本来就密）
const SHOT_GAP: f32 = 2.0;

fn queue_row_h(scale: f32) -> f32 {
    (ROW_H_BASE * scale).max(ROW_H_MIN)
}

fn font_scale(ui: &AppWindow) -> f32 {
    let si = (ui.get_font_size_index().max(0) as usize).min(FONT_SCALES.len() - 1);
    FONT_SCALES[si]
}

/// 每行的 y 与画布总高。分组标题的高度算在它下面那张卡的头上：
/// 卡片用负数 y 把标题画在头顶，标题于是永远跟着自己那张卡一起让位
fn queue_geom(firsts: &[bool], row_h: f32, grouped: bool) -> (Vec<f32>, f32) {
    let mut ys = Vec::with_capacity(firsts.len());
    let mut cursor = 0.0f32;
    for &first in firsts {
        if grouped && first {
            cursor += HEADER_H;
        }
        ys.push(cursor);
        cursor += row_h + ROW_GAP;
    }
    let total = if firsts.is_empty() {
        0.0
    } else {
        cursor - ROW_GAP
    };
    (ys, total)
}

/// 拖动过程中的「连续让位」位移：第 `i` 行相对原位该移动多少像素。
///
/// 以按下那一行 `from` 为原点，`delta` 是累计纵向位移（向下为正）。按行依次跟随：
/// 紧邻的那张从 0 开始、1:1 地往上收，收满一格后下一张才接着动。换成公式就是
/// 「已经走完的格数 + 当前格内的进度」，最多只移动一格。
///
/// 这样拖动卡下移 10px，下面的卡就同步上移 10px，而不是等跨过落位阈值才跳一格。
fn drag_follow_offset(i: usize, from: usize, delta: f32, step: f32) -> f32 {
    if i == from || !delta.is_finite() || !step.is_finite() || step < 4.0 {
        return 0.0;
    }
    if delta > 0.0 {
        // 往下拖：下面的行往上收（负 y）
        if i <= from {
            return 0.0;
        }
        let passed = delta / step - (i - from) as f32 + 1.0;
        -step * passed.clamp(0.0, 1.0)
    } else if delta < 0.0 {
        // 往上拖：上面的行往下让（正 y）
        if i >= from {
            return 0.0;
        }
        let passed = -delta / step - (from - i) as f32 + 1.0;
        step * passed.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 把连续位移加到一组基础 y 上。`lo..=hi` 是允许移动的范围：
/// 队列分组时只在本组内让位，跨组的那几行保持不动。
fn drag_follow_ys(
    base: &[f32],
    from: usize,
    delta: f32,
    step: f32,
    lo: usize,
    hi: usize,
) -> Vec<f32> {
    let mut ys = base.to_vec();
    if ys.is_empty() {
        return ys;
    }
    let hi = hi.min(ys.len() - 1);
    for (i, y) in ys.iter_mut().enumerate().take(hi + 1).skip(lo) {
        *y += drag_follow_offset(i, from, delta, step);
    }
    ys
}

/// 队列分组开启时，拖动只允许影响按下那张所在的那一段连续组。
fn queue_follow_bounds(app: &App, from: usize) -> (usize, usize) {
    let n = app.views.len();
    if n == 0 || from >= n {
        return (0, 0);
    }
    if !app.queue_grouped {
        return (0, n - 1);
    }
    let keys: Vec<&str> = app.views.iter().map(|v| project_key_of(&v.id)).collect();
    let gids = group_ids(&keys);
    let g = gids[from];
    let lo = gids.iter().position(|x| *x == g).unwrap_or(0);
    let hi = gids
        .iter()
        .rposition(|x| *x == g)
        .unwrap_or(n - 1);
    (lo, hi)
}

fn rebuild_queue(ui: &AppWindow, app: &App) {
    let me = app.back.client().map(|c| c.me().to_string());
    let me = me.as_deref();
    let n = app.views.len();
    let model = ui.get_queue();
    // 拖动中不做「预览重排」：数据行留在原位，用 y 的连续偏移让位。
    // 被拖的那一行整行跳过：它的 y 必须冻住，否则里面那个 TouchArea 的 mouse-y
    // 会跟着自己一起跑（等于自己喂自己），拖动会抖成筛子
    let drag = app
        .task_drag
        .as_ref()
        .filter(|d| model.row_count() == n && d.total == n && d.from < n && d.target < n);
    // 分组归属仍按「松手后会插到 target」算：标题该挂在哪张卡头上，跟预览顺序走。
    // 但卡片数据本身不搬家，否则连续让位期间行内容会来回换人。
    let mut preview_order: Vec<usize> = (0..n).collect();
    if let Some(d) = drag {
        move_item_to(&mut preview_order, d.from, d.target);
    }
    let keys: Vec<&str> = preview_order
        .iter()
        .map(|&oi| project_key_of(&app.views[oi].id))
        .collect();
    let flags = group_split(&keys);
    // 第 i 个任务在预览顺序里的位置：取它的分组标题属性
    let mut pos_of = vec![0usize; n];
    for (p, &oi) in preview_order.iter().enumerate() {
        pos_of[oi] = p;
    }
    let row_h = queue_row_h(font_scale(ui));
    // y 的基础几何按「原始顺序」算，再叠加连续偏移。不能拿预览顺序的几何，
    // 否则 target 一变就会整段瞬移，连续跟手就白做了
    let orig_keys: Vec<&str> = app
        .views
        .iter()
        .map(|v| project_key_of(&v.id))
        .collect();
    let orig_flags = group_split(&orig_keys);
    let orig_firsts: Vec<bool> = orig_flags.iter().map(|f| f.0).collect();
    let (base, total) = queue_geom(&orig_firsts, row_h, app.queue_grouped);
    let (ys, gap) = match drag {
        Some(d) => {
            let (lo, hi) = queue_follow_bounds(app, d.from);
            let ys = drag_follow_ys(&base, d.from, d.delta, row_h + ROW_GAP, lo, hi);
            (ys, base.get(d.target).copied().unwrap_or(0.0))
        }
        None => (base.clone(), 0.0),
    };
    let make = |i: usize| {
        let v = &app.views[i];
        let p = pos_of[i];
        let (first, count) = flags[p];
        let hip_tone = hip_tone_of(app, project_key_of(&v.id));
        qtask_of(
            v,
            me,
            (first, hip_label_of(&v.id, &v.shot), count),
            ys[i],
            row_h,
            hip_tone,
        )
    };
    if model.row_count() == n {
        for i in 0..n {
            if drag.is_some_and(|d| d.from == i) {
                continue;
            }
            model.set_row_data(i, make(i));
        }
    } else {
        let rows: Vec<QTask> = (0..n).map(make).collect();
        ui.set_queue(ModelRc::new(VecModel::from(rows)));
    }
    ui.set_queue_row_h(row_h);
    ui.set_queue_total_h(total);
    ui.set_drag_gap_y(gap);
    ui.set_queue_count(n.to_string().into());

    let running = app
        .views
        .iter()
        .filter(|v| v.status == JobStatus::Running.label())
        .count();
    let queued = app
        .views
        .iter()
        .filter(|v| v.status == JobStatus::Queued.label())
        .count();
    let failed = app
        .views
        .iter()
        .filter(|v| v.status == JobStatus::Failed.label())
        .count();
    let (mut st, mut tone) = if running > 0 {
        (format!("运行中 · {} 执行 / {} 排队", running, queued), 1)
    } else if queued > 0 {
        // 只是排队、还没点开始，不该写「运行中」
        (format!("待执行 · {} 排队", queued), 4)
    } else {
        ("空闲".to_string(), 0)
    };
    if failed > 0 {
        st.push_str(&format!(" · {} 失败", failed));
        tone = 3;
    }
    // 操作端：连接状态比队列状态更急——「看着像空闲」其实是断了连不上，
    // 用户会以为一切正常。所以断线单独盖掉状态灯
    if app.back.is_client() {
        if app.link.connected {
            st = format!("↔ {} · {st}", app.link.peer);
        } else {
            let why = if app.link.why.is_empty() {
                String::new()
            } else {
                format!(" · {}", truncate(&app.link.why, 36))
            };
            st = format!("未连接调度中心{why} · {st}");
            tone = 3;
        }
    }
    ui.set_status_text(st.into());
    // 顶栏状态灯跟着走：灰=空闲，蓝=运行，琥珀=待执行，红=有失败
    ui.set_status_tone(tone);
}

/// 拖动中每帧只改 y。行内容、分组归属都没变，整表拼字符串在这里是纯浪费，
/// 鼠标事件一密集就会拖慢跟手感。
fn apply_queue_follow(ui: &AppWindow, app: &App) {
    let Some(d) = app.task_drag.as_ref() else { return };
    let n = app.views.len();
    let model = ui.get_queue();
    if model.row_count() != n || d.from >= n {
        return;
    }
    let row_h = queue_row_h(font_scale(ui));
    let orig_keys: Vec<&str> = app
        .views
        .iter()
        .map(|v| project_key_of(&v.id))
        .collect();
    let orig_flags = group_split(&orig_keys);
    let orig_firsts: Vec<bool> = orig_flags.iter().map(|f| f.0).collect();
    let (base, _) = queue_geom(&orig_firsts, row_h, app.queue_grouped);
    let (lo, hi) = queue_follow_bounds(app, d.from);
    let ys = drag_follow_ys(&base, d.from, d.delta, row_h + ROW_GAP, lo, hi);
    ui.set_drag_gap_y(base.get(d.target).copied().unwrap_or(0.0));
    // 只有这一段的 y 会变；拖动中每帧遍历全队列再 clone 行数据会明显拖慢长队列
    for i in lo..=hi {
        if i == d.from || i >= n {
            continue;
        }
        let Some(mut row) = model.row_data(i) else { continue };
        if (row.y - ys[i]).abs() > 0.01 {
            row.y = ys[i];
            model.set_row_data(i, row);
        }
    }
}

fn signature(views: &[JobView]) -> String {
    let mut s = String::new();
    for v in views {
        s.push_str(&v.id);
        s.push('=');
        s.push_str(&v.status);
        s.push(';');
    }
    s
}

// ───────────────────────── 队列增删 ─────────────────────────

fn default_range(p: &Project, n: &NodeInfo) -> FrameSet {
    let a = n.fstart.unwrap_or(p.global.0);
    let b = n.fend.unwrap_or(p.global.1);
    FrameSet::span(a, b)
}

fn make_spec(app: &App, pi: usize, ni: usize) -> Option<JobSpec> {
    let p = app.projects.get(pi)?;
    let n = p.nodes.get(ni)?;
    let id = job_id(&p.key, &n.path);
    let fr = app
        .ranges
        .get(&id)
        .cloned()
        .unwrap_or_else(|| default_range(p, n));
    // 顺序执行标记跟着任务走：取消勾选再加回来、甚至重启程序，都还记着
    let sequential = app
        .jobs
        .iter()
        .find(|j| j.id == id)
        .map(|j| j.sequential)
        .unwrap_or(false);
    Some(JobSpec {
        id,
        owner: remote::host_of_me(),
        project_key: p.key.clone(),
        hip: p.hip.clone(),
        hython: p.hython.clone(),
        houdini: p.houdini.clone(),
        shot: p.shot.clone(),
        node_path: n.path.clone(),
        node_type: n.ntype.clone(),
        category: n.cat(),
        output: n.output.clone().unwrap_or_default(),
        frames: fr,
        sequential,
    })
}

/// 插入任务：同工程的归入自己的分组，组内缓存永远排在渲染之前（之后可手动上下调）
fn insert_job(app: &mut App, spec: JobSpec) {
    // 判重看「已入队」而不是 app.jobs：操作端的 app.jobs 永远是空的，
    // 用后者判会让同一节点被反复提交
    if app.queued.contains_key(&spec.id) {
        return;
    }
    // 状态立即转给界面，不等引擎回环（回环要等下一轮调度）
    app.queued.insert(spec.id.clone(), JobStatus::Queued);
    let title = spec.title();
    if app.back.is_client() {
        // 操作端：位置由对端按工程分组决定（没有对应工程时排到队尾）。这里只攒着，
        // 等 sync_jobs 一次性发出去——勾 30 个节点不该发 30 条消息
        app.submit_buf.push(spec);
        app.log_dirty = true;
        app.log.push(format!(
            "{}  已提交到调度中心：{}",
            pyproc::now_hms(),
            title
        ));
        return;
    }
    // 归入同一工程的分组里（没有该工程时排到队尾），组内仍缓存先于渲染
    let pos = {
        let items: Vec<(&str, Category)> = app
            .jobs
            .iter()
            .map(|j| (j.project_key.as_str(), j.category))
            .collect();
        grouped_insert_pos(&items, &spec.project_key, spec.category)
    };
    app.jobs.insert(pos, spec);
    app.log_dirty = true;
    app.log.push(format!(
        "{}  已加入执行区：{}",
        pyproc::now_hms(),
        title
    ));
}

fn remove_job(app: &mut App, id: &str) {
    app.queued.remove(id);
    if app.back.is_client() {
        // 还没发出去的提交直接撤回，别出现「刚移除又被提交」的来回
        app.submit_buf.retain(|s| s.id != id);
        if let Some(c) = app.back.client() {
            c.remove(vec![id.to_string()]);
        }
        return;
    }
    app.jobs.retain(|j| j.id != id);
}

fn queue_everything(app: &mut App) {
    let n = app.projects.len();
    for pi in 0..n {
        let count = app.projects[pi].nodes.len();
        for ni in 0..count {
            if let Some(spec) = make_spec(app, pi, ni) {
                insert_job(app, spec);
            }
        }
    }
    sync_jobs(app);
}

fn sync_jobs(app: &mut App) {
    if app.back.is_client() {
        // 操作端不整表替换：入队走 SubmitJobs、出队走 RemoveJobs，
        // 顺序由对端持有。这里只把攒着的提交换成一次请求
        if !app.submit_buf.is_empty() {
            let batch = std::mem::take(&mut app.submit_buf);
            if let Some(c) = app.back.client() {
                c.submit(&batch);
            }
        }
        return;
    }
    app.back.send(Cmd::SetJobs(app.jobs.clone()));
}

// ───────────────────────── 交互动作 ─────────────────────────

fn toggle_node(ui: &AppWindow, app: &mut App, idx: usize) {
    // 入队要读帧范围：先把还没提交的编辑落地，别让新任务带着旧范围进去
    flush_draft(ui, app);
    let Some(&(pi, ni)) = app.visible.get(idx) else {
        return;
    };
    let Some(spec) = make_spec(app, pi, ni) else {
        return;
    };
    if app.queued.contains_key(&spec.id) {
        let id = spec.id.clone();
        remove_job(app, &id);
    } else {
        insert_job(app, spec);
    }
    sync_jobs(app);
    // 「只看未加入」下勾选会让这一行消失，只能整表重建；平时只刷这一行
    if app.only_unadded {
        rebuild_nodes(ui, app);
    } else {
        refresh_row(app, idx);
    }
}

fn select_all(ui: &AppWindow, app: &mut App, on: bool) {
    flush_draft(ui, app);
    let list = app.visible.clone();
    for (pi, ni) in list {
        let Some(spec) = make_spec(app, pi, ni) else {
            continue;
        };
        if on {
            insert_job(app, spec);
        } else {
            let id = spec.id.clone();
            remove_job(app, &id);
        }
    }
    sync_jobs(app);
    rebuild_nodes(ui, app);
}

/// 从工程列表里移除一个工程：连带撤掉它在执行区里的任务、帧范围覆盖和数据库记录。
fn remove_project(ui: &AppWindow, app: &mut App, idx: usize) {
    if idx >= app.projects.len() {
        return;
    }
    let p = app.projects.remove(idx);

    let ids: Vec<String> = app
        .jobs
        .iter()
        .filter(|j| j.project_key == p.key)
        .map(|j| j.id.clone())
        .collect();
    app.jobs.retain(|j| j.project_key != p.key);
    for id in &ids {
        app.queued.remove(id);
        app.ui_db.delete_job(id);
    }

    let prefix = format!("{}::", p.key);
    app.ranges.retain(|k, _| !k.starts_with(&prefix));
    save_ranges(app);
    app.ui_db.delete_project(&p.key);

    // 引擎那边：还在跑的任务会收到停止请求，结束后自行清理
    sync_jobs(app);
    app.views.retain(|v| v.key != p.key);

    let n = app.projects.len();
    let cur = if n == 0 {
        0
    } else {
        (ui.get_current_shot().max(0) as usize).min(n - 1) as i32
    };
    ui.set_current_shot(cur);

    push_log(
        app,
        format!(
            "{}  已移除工程 {}（连带 {} 个执行区任务）",
            pyproc::now_hms(),
            p.shot,
            ids.len()
        ),
    );
    rebuild_shots(ui, app);
    rebuild_nodes(ui, app);
    rebuild_queue(ui, app);
}

/// 拖动排序的两个纯计算：位移→落位下标、以及「搬走 + 插入」的移动语义。
/// 单独拆出来是因为它们最容易算错（夹紧边界、跨多格），而界面部分不好写单测。
fn drag_target(from: usize, want: i32, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (from as i32 + want).clamp(0, len as i32 - 1) as usize
}

/// 拖动落位：把「累计位移（像素）」换算成目标行，带 ±0.62 格的滞回。
///
/// 直接 `round` 会在半格处反复翻转——鼠标停在 0.5 格附近手抖 1px，落点就在两行
/// 之间来回跳，看起来像「卡住了在抽搐」。这里要求越过 0.62 格才换，中间的稳定区
/// 有 1.24 格宽，手抖（通常 <0.1 格）碰不到边。一甩手跨很多格时循环会一路收敛，
/// 不会一次只挪一行。
fn drag_slot(delta: f32, step: f32, from: usize, cur: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let last = len - 1;
    if !delta.is_finite() || !step.is_finite() || step < 8.0 {
        return cur.min(last);
    }
    const HYST: f32 = 0.62;
    let mut c = cur.min(last) as i32;
    loop {
        // 相对「当前落位」偏了几格。用 cur 而不是 from 做基准，才能连续跨多格
        let rel = delta / step - (c - from as i32) as f32;
        if rel > HYST && c < last as i32 {
            c += 1;
        } else if rel < -HYST && c > 0 {
            c -= 1;
        } else {
            return c as usize;
        }
    }
}

/// 每行属于第几组（分组标题行靠它画：同 group id 的连续段是一组）。
fn group_ids(keys: &[&str]) -> Vec<usize> {
    let mut out = vec![0usize; keys.len()];
    let mut g = 0usize;
    for i in 0..keys.len() {
        if i > 0 && keys[i] != keys[i - 1] {
            g += 1;
        }
        out[i] = g;
    }
    out
}

/// 分组开启时把落位夹在本组内。
///
/// 跨组换位会把任务插到别的工程那段中间，破坏「同一工程的任务在队列里连续」这条
/// 不变量（分组标题行就是照它画的）。顺带也躲掉了一个老误差：组标题行高 23px
/// 没算进「一行多高」的步长里，跨组时落点会早/晚半张卡。
fn clamp_to_group(gids: &[usize], from: usize, target: usize) -> usize {
    let Some(g) = gids.get(from) else {
        return target;
    };
    let start = gids.iter().position(|x| x == g).unwrap_or(0);
    let end = gids.iter().rposition(|x| x == g).map_or(gids.len(), |i| i + 1);
    target.clamp(start, end.saturating_sub(1))
}

/// 把 `cur` 处的工程搬到 `target` 处，中间的元素顺次让位。
///
/// 用 remove + insert 而不是 swap：swap 只交换两端，跨两格以上时中间的工程
/// 会留在原地，拖动看起来像「卡片乱跳」。
fn move_project_to(projects: &mut Vec<Project>, cur: usize, target: usize) {
    move_item_to(projects, cur, target);
}

/// 通用版：拖到第 `target` 位（执行区的任务列表也用它）
fn move_item_to<T>(v: &mut Vec<T>, cur: usize, target: usize) {
    if cur >= v.len() || target >= v.len() || cur == target {
        return;
    }
    let x = v.remove(cur);
    v.insert(target, x);
}

/// 拖动开始：记下按下的那张卡，顺序此刻不动。
///
/// 幽灵层要照着一张卡画，但拖动期间它已经隐进「空壳」里了，所以先把行数据复制一份；
/// 起点 y 也一并记下——幽灵层的坐标就是 `起点 + 位移`，不跟着几何变化走。
fn begin_project_drag(ui: &AppWindow, app: &mut App, idx: usize) {
    let n = app.projects.len();
    if idx >= n {
        app.proj_drag = None;
        ui.set_drag_shot(-1);
        return;
    }
    app.proj_drag = Some(ProjDrag {
        from: idx,
        target: idx,
        total: n,
        delta: 0.0,
    });
    if let Some(row) = app.shot_rows.row_data(idx) {
        ui.set_shot_drag_home_y(row.y);
        ui.set_drag_row_shot(row);
    }
    ui.set_shot_drag_dy(0.0);
    ui.set_drag_shot(idx as i32);
}

/// 拖动中：`delta` 是相对按下点的累计纵向位移，`step` 是单行高度（行高 + 间隙）。
///
/// 位移的参照物始终是「按下时那个卡片组件」——它的 y 在拖动期间被冻住，所以每次都能
/// 从原点重新算落位，不需要累加、也不会越拖越偏。
/// 这里**不搬顺序**：`target` 只决定松手落点，别的行由 `apply_shot_follow` 按累计
/// 位移连续让位——拖动卡下移多少，下面的卡就同步上移多少。
fn project_drag_move(ui: &AppWindow, app: &mut App, idx: usize, delta: f32, step: f32) {
    let Some(from) = app.proj_drag.as_ref().map(|d| d.from) else { return };
    // 拖动中所有卡片都在报位移（各自坐标系里算出来的），只认被按下的那一张。
    // 用组件下标比，不能用 key：行数据会因解析状态刷新而换人
    if idx != from {
        return;
    }
    if !delta.is_finite() || !step.is_finite() || step < 4.0 {
        return;
    }
    // 幽灵层每帧都要跟手，所以这个值放在任何返回之前
    ui.set_shot_drag_dy(delta);
    let want = (delta / step).round() as i32;
    let target = drag_target(from, want, app.projects.len());
    if let Some(d) = app.proj_drag.as_mut() {
        d.delta = delta;
        d.target = target;
    }
    // 每帧都算连续偏移，而不是等 target 变化才重排。
    // 半行时紧邻的卡已经上移半行，松手若没越过落位阈值再滑回去
    apply_shot_follow(ui, app);
}

/// 拖动结束：真的挪过位置才搬工程、落库、重排队列、写日志。
///
/// 只是点一下选中时 `target == from`，这里什么都不做；顺序偏好靠 `save_project_order`
/// 写进 meta，重启后由 `apply_project_order` 还原。
fn end_project_drag(ui: &AppWindow, app: &mut App) {
    let Some(d) = app.proj_drag.take() else {
        ui.set_drag_shot(-1);
        return;
    };
    ui.set_drag_shot(-1);
    ui.set_shot_drag_dy(0.0);
    ui.set_shot_gap_y(0.0);
    if d.target == d.from || d.target >= app.projects.len() || d.from >= app.projects.len() {
        // 没挪窝：把让位弹回原样
        rebuild_shots(ui, app);
        return;
    }

    // 选中项跟着被拖的那张卡走，别让中栏突然跳到别的工程。
    // 顺序还没搬，此刻的 current-shot 指的就是原来那个工程，按 key 重新定位即可
    let sel_key = usize::try_from(ui.get_current_shot().max(0))
        .ok()
        .and_then(|i| app.projects.get(i))
        .map(|p| p.key.clone());
    move_project_to(&mut app.projects, d.from, d.target);
    if let Some(k) = sel_key {
        if let Some(pos) = app.projects.iter().position(|p| p.key == k) {
            ui.set_current_shot(pos as i32);
        }
    }

    let name = app.projects[d.target].shot.clone();
    let pos = d.target + 1;
    save_project_order(app);
    reorder_jobs_by_project(app);
    sync_jobs(app);
    push_log(
        app,
        format!("{}  工程顺序调整：{} 拖到第 {} 位", pyproc::now_hms(), name, pos),
    );
    rebuild_shots(ui, app);
    // 中栏还停着拖动前的那个工程的节点，落位后统一重建一次
    rebuild_nodes(ui, app);
}

/// 执行区任务按工程顺序重排：同一工程内的相对顺序（缓存先于渲染、提交先后）
/// 保持不变，只把整组按左栏的顺序挪。`slice::sort_by_key` 是稳定排序，
/// 正好满足「组内不变」。
fn reorder_jobs_by_project(app: &mut App) {
    if app.back.is_client() {
        // 操作端不持有任务顺序（顺序在调度中心那边），本地 app.jobs 恒空
        return;
    }
    sort_jobs_by_project_order(&app.projects, &mut app.jobs);
}

fn sort_jobs_by_project_order(projects: &[Project], jobs: &mut Vec<JobSpec>) {
    let order: HashMap<&str, usize> = projects
        .iter()
        .enumerate()
        .map(|(i, p)| (p.key.as_str(), i))
        .collect();
    jobs.sort_by_key(|j| order.get(j.project_key.as_str()).copied().unwrap_or(usize::MAX));
}

// ───────────────────────── 执行区卡片拖动排序 ─────────────────────────
// 交互和左栏工程卡一致（按下抓取 / 按累计位移换算落位 / 松手收尾），但落位不是
// 自己搬本地列表就完事——队列顺序由引擎持有（操作端还在对端），所以每次跨位都
// 发一条「挪到第 N 位」的指令，界面等引擎快照回来再变。

fn begin_task_drag(ui: &AppWindow, app: &mut App, id: &str) {
    // 行号从当前快照现查：拖动开始这一刻它就是第几行。
    // 整段拖动里列表顺序冻结，所以这个下标不会再漂
    let Some(i) = app.views.iter().position(|v| v.id == id) else {
        finish_drag_ui(ui);
        app.task_drag = None;
        return;
    };
    app.task_drag = Some(TaskDrag {
        id: id.to_string(),
        from: i,
        target: i,
        total: app.views.len(),
        delta: 0.0,
    });
    // 幽灵层要照着一张卡画，但拖动期间它已经隐进「空壳」里了，所以先复制一份数据
    if let Some(row) = ui.get_queue().row_data(i) {
        ui.set_drag_row(row);
    }
    ui.set_drag_task(id.into());
    ui.set_drag_slot(i as i32);
    ui.set_drag_target(i as i32);
}

/// 拖动收尾时把界面上那三个"正在拖"的标记一起清掉。
///
/// 三处都要清：卡片抬起态看 `drag-slot`、落点线看 `drag-target`、其余卡片的悬停
/// 抑制看 `drag-task`。漏一个就会出现"松手后还有东西留在抬起状态"。
fn finish_drag_ui(ui: &AppWindow) {
    ui.set_drag_task("".into());
    ui.set_drag_slot(-1);
    ui.set_drag_target(-1);
}

fn task_drag_move(ui: &AppWindow, app: &mut App, idx: usize, delta: f32, step: f32) {
    // 拖动中每个被按住的卡片都会报位移，认**组件下标**：拖动期间列表不换位，
    // 下标稳定；任务 id 会因为进度回报刷新而在这张卡里变成别的任务
    let Some((from, cur)) = app
        .task_drag
        .as_ref()
        .filter(|d| d.from == idx)
        .map(|d| (d.from, d.target))
    else {
        return;
    };
    if !delta.is_finite() || !step.is_finite() || step < 4.0 {
        return;
    }
    let len = app.views.len();
    let mut target = drag_slot(delta, step, from, cur, len);
    // 分组开启时不许跨组：跨组会把任务插到别的工程那段中间，分组标题行就乱了
    if app.queue_grouped {
        let keys: Vec<&str> = app.views.iter().map(|v| project_key_of(&v.id)).collect();
        target = clamp_to_group(&group_ids(&keys), from, target);
    }
    // 累计位移每帧都要存：队列进度回推会顺手调 rebuild_queue，靠它复原当前让位
    if let Some(d) = app.task_drag.as_mut() {
        d.delta = delta;
        d.target = target;
    }
    if target == cur {
        // 落点没变，但手已经动了：只改 y，别的行 1:1 跟手让位
        apply_queue_follow(ui, app);
    } else {
        // 落点跨格：分组标题的归属要重算。顺序 / 数据库 / 引擎此刻一个都不碰
        ui.set_drag_target(target as i32);
        rebuild_queue(ui, app);
    }
}

fn end_task_drag(ui: &AppWindow, app: &mut App) {
    let Some(d) = app.task_drag.take() else {
        finish_drag_ui(ui);
        return;
    };
    finish_drag_ui(ui);
    if d.target == d.from {
        // 拖回原位也要重建一次：中途让位过的行得滑回去
        rebuild_queue(ui, app);
        return;
    }

    if app.back.is_client() {
        // 操作端：顺序在对端，一条相对位移过去让它一次搬到位
        // （以前每跨一格发一条，对端要连做几次全表重排）
        if let Some(c) = app.back.client() {
            c.move_job(d.id.clone(), d.target as i32 - d.from as i32);
        }
    } else if let Some(i) = app.jobs.iter().position(|j| j.id == d.id) {
        // 本地：一次搬到位，只同步一次。引擎的 SetJobs 会按新顺序重写 jobs.ord，
        // 所以拖完不需要另外存 meta
        move_item_to(&mut app.jobs, i, d.target);
        sync_jobs(app);
        // 视图顺序就地改掉，界面立刻到位，不用等引擎回推那一下
        if let Some(v) = app.views.iter().position(|v| v.id == d.id) {
            move_item_to(&mut app.views, v, d.target);
        }
    } else {
        rebuild_queue(ui, app);
        return;
    }
    // 落位后按真实顺序重排几何：预览时被冻住的那一行这时才会回到自己的槽位
    rebuild_queue(ui, app);

    let title = d
        .id
        .rsplit(':')
        .next()
        .unwrap_or(&d.id)
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    push_log(
        app,
        format!(
            "{}  队列顺序调整：{} 挪到第 {} 位",
            pyproc::now_hms(),
            title,
            d.target + 1
        ),
    );
}

/// 界面回归专用：不抓鼠标，直接把「拖到第 to 行」走一遍。
/// `release = false` 停在拖动中途，供快照截幽灵层；`true` 会松手，走真的落位重排。
fn debug_drag_to(ui: &AppWindow, from: usize, to: i32, frac: f32, release: bool) {
    let Some(row) = ui.get_queue().row_data(from) else {
        return;
    };
    ui.set_drag_home_y(row.y);
    ui.set_drag_row(row.clone());
    ui.set_drag_armed(false);
    ui.invoke_task_drag_start(row.nid.clone());
    let step = ui.get_queue_row_h() + 5.0;
    let dy = ((to - from as i32) as f32 + frac) * step;
    ui.set_drag_dy(dy);
    ui.invoke_task_drag_move(from as i32, dy, step);
    eprintln!(
        "drag-sim: row_h={} total={} home_y={} dy={} gap_y={}",
        ui.get_queue_row_h(),
        ui.get_queue_total_h(),
        row.y,
        dy,
        ui.get_drag_gap_y()
    );
    for i in 0..ui.get_queue().row_count() {
        if let Some(r) = ui.get_queue().row_data(i) {
            eprintln!("drag-sim: #{i} y={} first={} {}", r.y, r.group_first, r.title);
        }
    }
    if release {
        ui.set_drag_dy(0.0);
        ui.invoke_task_drag_end();
        let ids: Vec<String> = (0..ui.get_queue().row_count())
            .filter_map(|i| ui.get_queue().row_data(i).map(|r| r.title.to_string()))
            .collect();
        eprintln!("drag-sim: 落位后 = {ids:?}");
    }
}

// ───────────────────────── 帧范围编辑 ─────────────────────────// 「输入过程」和「生效」必须分开。TextInput 每敲一个字符都会触发 edited，
// 而 1001-1050 改成 1001-1060 的路上必然经过 「1001-」/「1001-106」 这种中间态，
// 它们在语义上一定非法（结束帧还没打完 / 比起始帧小）。所以：
//   edited    → 只记草稿、只决定描边颜色；不写库、不重建、不报错、不覆盖输入
//   committed → 回车或失焦才解析提交；成功写库，失败保留文本 + 红框 + 一条日志
// 这样用户打字时不会被自己的中间态打断，也不会因为一次输入往队列里灌进 1-1、10-10 这类脏范围。

/// 只判断「这串字符还像不像个帧集合」，用于打字时的红框。
/// 空串、只打了半截（`1001-`）、末尾多一个逗号都不算错 —— 那是还没输完。
/// `1001-106` 也不算错，倒序要到提交时才有结论。
fn range_draft_bad(s: &str) -> bool {
    for tok in s.split([',', '，', ';', '；', '、']) {
        let t: String = tok
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| match c {
                '–' | '—' | '~' | '～' | '至' | '到' => '-',
                c => c,
            })
            .collect();
        if t.is_empty() {
            continue;
        }
        let mut dashes = 0;
        for c in t.chars() {
            match c {
                '0'..='9' => {}
                '-' => {
                    dashes += 1;
                    if dashes > 1 {
                        return true;
                    }
                }
                // 字母、小数点之类根本不像帧范围，立刻标红
                _ => return true,
            }
        }
    }
    false
}

fn parse_frames(s: &str) -> Result<FrameSet, FrameErr> {
    FrameSet::parse(s)
}

/// 打字中：只存草稿 + 决定红框，模型和库都不动
fn edit_range_draft(ui: &AppWindow, app: &mut App, idx: usize, text: String) {
    let bad = range_draft_bad(&text);
    app.draft = Some((idx, text));
    ui.set_range_invalid(if bad { idx as i32 } else { -1 });
}

/// 回车 / 失焦 / 点按钮前的强制提交：只有这里会真正改队列和库
fn commit_range(ui: &AppWindow, app: &mut App, idx: usize, text: String) {
    app.draft = None;
    let Some(&(pi, ni)) = app.visible.get(idx) else {
        ui.set_range_invalid(-1);
        return;
    };
    let (pkey, npath, defr) = {
        let Some(p) = app.projects.get(pi) else { return };
        let Some(n) = p.nodes.get(ni) else { return };
        (p.key.clone(), n.path.clone(), default_range(p, n))
    };
    let id = job_id(&pkey, &npath);

    let fr = match parse_frames(&text) {
        Ok(v) => v,
        Err(e) => {
            // 关键：不写库、不重建、不改写输入框。留着用户打的字 + 红框，他可以接着改
            ui.set_range_invalid(idx as i32);
            let shown = if text.trim().is_empty() {
                "（空）".to_string()
            } else {
                text.clone()
            };
            let msg = match e {
                FrameErr::Format => format!(
                    "帧集合格式不对：「{shown}」，可以写 1001-1060，也可以写 1052,1055,1065-1070"
                ),
                FrameErr::Reversed(a, b) => format!(
                    "帧集合不合法：「{shown}」，{a}-{b} 的结束帧小于起始帧"
                ),
                FrameErr::TooMany => format!(
                    "帧集合太大：「{shown}」，单个任务最多 {} 帧",
                    frames::MAX_FRAMES
                ),
            };
            if app.last_range_err.as_ref().map(|(m, _)| m == &msg) != Some(true) {
                push_log(app, format!("{}  {msg}", pyproc::now_hms()));
                app.last_range_err = Some((msg, std::time::Instant::now()));
            }
            return;
        }
    };
    ui.set_range_invalid(-1);

    let cur = app.ranges.get(&id).cloned().unwrap_or_else(|| defr.clone());
    if cur != fr {
        if fr == defr {
            app.ranges.remove(&id);
        } else {
            app.ranges.insert(id.clone(), fr.clone());
        }
        if app.back.is_client() {
            // 操作端：只改已经提交到调度中心的那条。没提交的改动留在本地，
            // 下次勾选时随 JobSpec 一起带过去（那时它才存在）
            if app.queued.contains_key(&id) {
                app.back.send(Cmd::SetJobFrames(id.clone(), fr.label()));
            }
        } else if let Some(j) = app.jobs.iter_mut().find(|j| j.id == id) {
            j.frames = fr;
            sync_jobs(app);
        }
        save_ranges(app);
    }
    // 只刷这一行的模型（勾选态/状态徽标/规范写法）。
    // 注意：输入框一旦被用户打过字，`text: node.range` 这条绑定就被 TextInput
    // 自己解掉了（Slint 语义：命令式赋值会移除绑定），所以格子里仍然显示用户
    // 亲手打的那串字；规范写法（1052,1055,1056 → 1052,1055-1056）在右侧执行区
    // 卡片上能看到，重新解析/切工程后格子里也会变成规范写法。
    if app.only_unadded {
        rebuild_nodes(ui, app);
    } else {
        refresh_row(app, idx);
    }
}

/// 点「开始」/勾选/全选之前，把没提交的草稿先落地，
/// 否则失焦和点击的先后顺序不可靠，会出现「改完点了开始，跑的还是旧范围」
fn flush_draft(ui: &AppWindow, app: &mut App) {
    if let Some((idx, text)) = app.draft.take() {
        commit_range(ui, app, idx, text);
    }
}

fn save_ranges(app: &App) {
    // 存规范写法：{"key|/obj/xxx": "1052,1055-1056,1065-1070"}
    let map: HashMap<&str, String> = app
        .ranges
        .iter()
        .map(|(k, v)| (k.as_str(), v.label()))
        .collect();
    let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
    app.ui_db.set_meta("ranges", &json);
}

/// 读回帧范围覆盖。老库里是 `[起, 止]` 的数组，新的是 "1052,1055-1056" 字符串，
/// 两种都认，免得升级后用户的设置全丢
fn load_ranges(db: &Db) -> HashMap<String, FrameSet> {
    let mut out = HashMap::new();
    let Some(raw) = db.get_meta("ranges") else {
        return out;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return out;
    };
    let Some(obj) = v.as_object() else {
        return out;
    };
    for (k, val) in obj {
        let fr = match val {
            serde_json::Value::String(s) => FrameSet::parse(s).ok(),
            serde_json::Value::Array(a) if a.len() == 2 => match (a[0].as_i64(), a[1].as_i64()) {
                (Some(x), Some(y)) => Some(FrameSet::span(x as i32, y as i32)),
                _ => None,
            },
            _ => None,
        };
        if let Some(fr) = fr {
            out.insert(k.clone(), fr);
        }
    }
    out
}

// ───────────────────────── 导入 ─────────────────────────

fn collect_hips(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            for e in WalkDir::new(&p)
                .max_depth(10)
                .follow_links(false)
                .into_iter()
                .filter_map(Result::ok)
            {
                let path = e.path();
                if path.is_file() && is_hip(path) {
                    out.push(path.to_path_buf());
                }
            }
        } else if is_hip(&p) {
            out.push(p);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn is_hip(p: &std::path::Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()),
        Some(ref e) if e == "hip" || e == "hipnc"
    )
}

/// 解析串行闸门：一次拖很多 hip 时不要同时起一堆 hython，
/// 每个 hython 都要吃一份 Houdini 许可证，并发抢不到就会闪退。
static ANALYZE_GATE: Mutex<()> = Mutex::new(());

/// 起后台线程跑 analyze.py 解析一个工程。
/// hython 偶尔会在启动阶段闪退（许可证被占、Houdini 自身崩），
/// 十几秒内就失败的再来一次——真有问题的话第二次照样失败，不会更糟。
fn start_analyze(app: &mut App, idx: usize) {
    let Some(p) = app.projects.get(idx) else {
        return;
    };
    let (key, hip, hython) = (p.key.clone(), p.hip.clone(), p.hython.clone());
    app.projects[idx].loading = true;
    app.projects[idx].error = None;

    let tx = app.evt_tx.clone();
    std::thread::spawn(move || {
        let _serial = ANALYZE_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = std::time::Instant::now();
        let mut res = analyze::run(&hython, &hip, Duration::from_secs(300));
        if res.is_err() && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(800));
            res = analyze::run(&hython, &hip, Duration::from_secs(300));
        }
        match res {
            Ok(out) => {
                let mut nodes = out.data.nodes.clone();
                // 解析结果也过一遍：Python 侧已经排过，这里兜住老脚本 / 手改过的 JSON
                sort_nodes(&mut nodes);
                let payload = AnalyzePayload {
                    houdini: out
                        .data
                        .houdini
                        .clone()
                        .unwrap_or_else(|| hython.display().to_string()),
                    global: out.data.global.default_range(),
                    nodes,
                };
                let _ = tx.send(Event::Analyzed {
                    key,
                    result: Ok(payload),
                    logs: out.logs,
                });
            }
            Err(e) => {
                let _ = tx.send(Event::Analyzed {
                    key,
                    result: Err(e),
                    logs: Vec::new(),
                });
            }
        }
    });
}

/// 重解析当前选中的工程（解析失败后不必删了重加）
fn reanalyze(ui: &AppWindow, app: &mut App) {
    let idx = (ui.get_current_shot().max(0) as usize).min(app.projects.len().saturating_sub(1));
    let Some(p) = app.projects.get(idx) else {
        return;
    };
    push_log(
        app,
        format!("{}  重新解析 {} …", pyproc::now_hms(), p.shot),
    );
    start_analyze(app, idx);
    rebuild_shots(ui, app);
    rebuild_nodes(ui, app);
}

/// 切换当前工程使用的 Houdini 版本。
/// sel: 0 = 自动（跟随 hip 制作版本），i>0 = 本机第 i-1 个安装。
fn set_project_version(ui: &AppWindow, app: &mut App, sel: i32) {
    let idx = (ui.get_current_shot().max(0) as usize).min(app.projects.len().saturating_sub(1));
    let Some(p) = app.projects.get(idx) else {
        return;
    };
    let key = p.key.clone();
    let auto = p.auto_version.clone();

    let (target, how) = if sel <= 0 {
        let (ti, how) = resolve_install(&app.installs, app.hud_index, auto.as_deref());
        (ti.and_then(|i| app.installs.get(i).cloned()), how)
    } else {
        (app.installs.get(sel as usize - 1).cloned(), "手动指定")
    };
    let Some(inst) = target else {
        push_log(app, format!("{}  没有可用的 Houdini 安装", pyproc::now_hms()));
        rebuild_nodes(ui, app);
        return;
    };

    let same = app.projects[idx].hython == inst.hython;
    app.projects[idx].houdini = inst.version.clone();
    app.projects[idx].hython = inst.hython.clone();
    app.projects[idx].pinned = sel > 0;

    // 执行区里该工程的待跑任务同步换版本（正在跑的等它跑完，不受影响）
    let mut synced = 0usize;
    for j in app.jobs.iter_mut().filter(|j| j.project_key == key) {
        if j.hython != inst.hython {
            j.hython = inst.hython.clone();
            j.houdini = inst.version.clone();
            synced += 1;
        }
    }
    if synced > 0 {
        sync_jobs(app);
    }

    let p = app.projects[idx].clone();
    let _ = app.ui_db.save_project(&p);

    let mode = if sel > 0 {
        "手动锁定".to_string()
    } else {
        format!("自动 · {how}")
    };
    let mut line = format!(
        "{}  {} 改用 Houdini {}（{}）",
        pyproc::now_hms(),
        p.shot,
        inst.version,
        mode
    );
    if synced > 0 {
        line.push_str(&format!("，{} 个待执行任务已同步", synced));
    }
    if !same {
        line.push_str("，重新解析中…");
    }
    push_log(app, line);

    if !same {
        start_analyze(app, idx);
    }
    rebuild_shots(ui, app);
    rebuild_nodes(ui, app);
}

fn add_paths(ui: &AppWindow, app: &mut App, paths: Vec<PathBuf>) {
    let hips = collect_hips(paths);
    if hips.is_empty() {
        push_log(app, format!("{}  没有找到 .hip / .hipnc 文件", pyproc::now_hms()));
        return;
    }
    if app.installs.is_empty() {
        push_log(
            app,
            format!("{}  没有探测到 Houdini 安装，无法解析工程", pyproc::now_hms()),
        );
        return;
    }

    let mut added = 0usize;
    let mut first_new: Option<usize> = None;
    for hip in hips {
        if app.projects.iter().any(|p| p.hip == hip) {
            continue;
        }
        let shot = hip
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                hip.file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "shot".into())
            });
        // 逐 hip 认版本：读 hip 里记录的 _HIP_SAVEVERSION，挑本机对应安装
        let auto_ver = houdini::detect_hip_version(&hip);
        let (tid, how) = resolve_install(&app.installs, app.hud_index, auto_ver.as_deref());
        let Some(ti) = tid else {
            push_log(
                app,
                format!("{}  跳过 {}：本机没有可用的 Houdini", pyproc::now_hms(), hip.display()),
            );
            continue;
        };
        let install = app.installs[ti].clone();
        let vdesc = match &auto_ver {
            Some(v) if install.version == *v => format!("hip 制作版本 {v}"),
            Some(v) => format!("hip 制作版本 {v}，{}", how),
            None => how.to_string(),
        };        let proj = Project {
            key: hip.to_string_lossy().to_string(),
            hip: hip.clone(),
            shot,
            houdini: install.version.clone(),
            hython: install.hython.clone(),
            auto_version: auto_ver,
            pinned: false,
            nodes: Vec::new(),
            global: (1, 100),
            loading: true,
            error: None,
            hip_tone: next_free_hip_tone(&app.projects),
        };
        push_log(
            app,
            format!(
                "{}  开始解析 {}（{}；使用 Houdini {}）",
                pyproc::now_hms(),
                hip.display(),
                vdesc,
                install.version
            ),
        );
        if first_new.is_none() {
            first_new = Some(app.projects.len());
        }
        app.projects.push(proj);
        added += 1;
        let idx = app.projects.len() - 1;
        start_analyze(app, idx);
    }

    rebuild_shots(ui, app);
    if added == 0 {
        push_log(app, format!("{}  文件都已在列表中", pyproc::now_hms()));
        return;
    }
    if let Some(i) = first_new {
        ui.set_current_shot(i as i32);
    }
    rebuild_nodes(ui, app);
}

// ───────────────────────── main ─────────────────────────

use slint::private_unstable_api::re_exports as sk;

/// 字体设置：第 0 项是「系统默认」，其余从本机枚举（见 fonts.rs），常用字体置顶。
/// 下拉框里让用户认中文名，真正喂给 Slint 的是 `id`（族名）。
const FONT_SIZE_LABELS: &[&str] = &["紧凑 100%", "标准 115%", "舒适 130%", "大号 145%"];
const FONT_SCALES: &[f32] = &[1.0, 1.15, 1.3, 1.45];

/// 字体落地：正文族与字号倍率。全界面（含路径、帧号、日志）都走这一个族，
/// 所有字号在 UI 里都过 Fonts.size()。
///
/// 唯一的例外是「路径」：日文字体把 U+005C 画成「￥」，路径就成了 `Y:￥2026￥…`。
/// 这时只给路径类文字换一个反斜杠正常的族（见 `fonts::path_family`），
/// 正文族正常时两者相同，界面上仍然只有一个字体。
fn apply_fonts(ui: &AppWindow, fams: &[fonts::Family], family_idx: usize, size_idx: usize) {
    let g = ui.global::<Fonts>();
    let fi = family_idx.min(fams.len().saturating_sub(1));
    let si = size_idx.min(FONT_SCALES.len() - 1);
    let body = fams.get(fi).map(|f| f.id.as_str()).unwrap_or("");
    g.set_body(body.into());
    g.set_path(fonts::path_family(body, fams).into());
    g.set_scale(FONT_SCALES[si]);
}

/// 字号换了就得把两块画布的行几何重算一遍。
///
/// 行高（`queue_row_h` / `shot_row_h`）是跟着字号倍率算的，而倍率在 `apply_fonts`
/// 里才落到界面全局。启动时 `rebuild_*` 跑在字体生效之前，读到的是默认档：
/// 卡片按 1.15 档的高度排好，字体却已经是 1.45 档 —— 结果卡片互相压、空位比卡片高。
fn refit_row_geometry(ui: &AppWindow, app: &mut App) {
    rebuild_shots(ui, app);
    rebuild_queue(ui, app);
}

/// 字体下拉的状态：全量列表、过滤后的可见项、以及真正生效的那一款。
///
/// `shown` 是「下拉下标 → 全量下标」的映射。过滤只改变下拉里显示什么，
/// 不动 `current`，所以搜了别的词再清空，界面字体还是原来那款。
struct FontPicker {
    all: Vec<fonts::Family>,
    shown: Vec<usize>,
    current: usize,
    filter: String,
}

impl FontPicker {
    fn new(all: Vec<fonts::Family>) -> Self {
        let mut p = Self {
            all,
            shown: Vec::new(),
            current: 0,
            filter: String::new(),
        };
        p.recompute();
        p
    }

    /// 按过滤词重算可见项（族名和中文显示名都参与匹配，忽略大小写）
    fn recompute(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        self.shown = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                needle.is_empty()
                    || f.label.to_lowercase().contains(&needle)
                    || f.id.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
    }

    /// 当前字体在下拉里的位置；被过滤掉时返回 -1（下拉显示空白，但字体不变）
    fn cursor(&self) -> i32 {
        self.shown
            .iter()
            .position(|&i| i == self.current)
            .map(|i| i as i32)
            .unwrap_or(-1)
    }

    /// 把可见项和选中位置推给界面。先换 model 再定 index：换 model 会让
    /// ComboBox 把 current-index 重新 clamp 一遍，顺序反了会指到别的字体上
    fn refresh(&self, ui: &AppWindow) {
        let labels: Vec<slint::SharedString> = self
            .shown
            .iter()
            .map(|&i| self.all[i].label.as_str().into())
            .collect();
        ui.set_font_families(ModelRc::new(VecModel::from(labels)));
        ui.set_font_family_index(self.cursor());
    }
}

/// 首次运行的默认窗口尺寸（逻辑像素）。Slint 那边不再写死，全由这里给
const DEFAULT_WIN_SIZE: (f32, f32) = (1600.0, 820.0);
/// 最小窗口尺寸：再小四栏就互相挤到看不清了
const MIN_WIN_SIZE: (f32, f32) = (1180.0, 660.0);

/// 上次关闭时的窗口尺寸（逻辑像素）+ 是否最大化；读不到就用默认值
fn saved_win_size(app: &App) -> (f32, f32, bool) {
    let read = |k: &str| app.ui_db.get_meta(k).and_then(|s| s.parse::<f32>().ok());
    let w = read("win_w").unwrap_or(DEFAULT_WIN_SIZE.0);
    let h = read("win_h").unwrap_or(DEFAULT_WIN_SIZE.1);
    let max = app.ui_db.get_meta("win_max").map(|v| v == "1").unwrap_or(false);
    (w, h, max)
}

/// 把存下来的尺寸夹进 [最小可用尺寸, 当前屏幕工作区]：
/// 上次在 4K 上关掉、这次换 1080p 打开，不至于开出一个比屏幕还大的窗口；
/// 反过来存了个针尖大的尺寸也不会把界面压成一团
fn clamp_win_size(w: f32, h: f32, area_w: f32, area_h: f32) -> (f32, f32) {
    let min_w = MIN_WIN_SIZE.0.min(area_w).max(320.0);
    let min_h = MIN_WIN_SIZE.1.min(area_h).max(240.0);
    (
        w.clamp(min_w, area_w.max(min_w)),
        h.clamp(min_h, area_h.max(min_h)),
    )
}

/// 启动时套用上次的尺寸。超出当前显示器工作区就夹回来（上次在大屏、这次换小屏）
fn restore_win_size(ui: &AppWindow, app: &App) {
    let (w, h, max) = saved_win_size(app);
    let sf = ui.window().scale_factor().max(0.5);
    let (aw, ah) = windrop::work_area();
    let (w, h) = clamp_win_size(w, h, aw as f32 / sf, ah as f32 / sf);
    ui.window().set_size(slint::LogicalSize::new(w, h));
    if max {
        ui.window().set_maximized(true);
    }
}

/// 退出确认框的说明文字：按当前执行中 / 排队的任务数给不同提醒。
/// 没有任务在执行时返回 `None` —— 这时不需要确认，关窗直接退出。
/// 只看计数、不读界面属性，方便直接单测。
fn quit_hint_text(running: usize, queued: usize) -> Option<String> {
    if running == 0 {
        return None;
    }
    Some(if queued == 0 {
        format!("当前有 {running} 个任务正在执行，退出将中断本次队列运行。")
    } else {
        format!("当前有 {running} 个任务正在执行、{queued} 个排队等待，退出将中断本次队列运行。")
    })
}

/// 当前快照里执行中 / 排队中的任务数（已结束的不算）。
fn quit_confirm_counts(app: &App) -> (usize, usize) {
    let mut running = 0;
    let mut queued = 0;
    for v in &app.views {
        match JobStatus::parse(&v.status) {
            JobStatus::Running => running += 1,
            JobStatus::Queued => queued += 1,
            _ => {}
        }
    }
    (running, queued)
}

/// 弹退出确认浮层：仅当有任务正在执行时打开，并返回是否打开了。
fn show_quit_confirm(ui: &AppWindow, app: &App) -> bool {
    let (running, queued) = quit_confirm_counts(app);
    let Some(hint) = quit_hint_text(running, queued) else {
        return false;
    };
    ui.set_quit_hint(hint.into());
    ui.set_quit_confirm_open(true);
    true
}

/// 把当前窗口尺寸记进 meta。物理像素按 scale-factor 折回逻辑像素再存，
/// 换了 DPI 也不会存出一个偏大一倍的数字。
/// 最大化时只记「最大化」标记、不覆盖宽高，这样下次取消最大化还能回到原来的尺寸。
fn save_win_size(ui: &AppWindow, app: &App) {
    let maxed = ui.window().is_maximized();
    if !maxed {
        let sf = ui.window().scale_factor().max(0.5);
        let size = ui.window().size();
        let (w, h) = (size.width as f32 / sf, size.height as f32 / sf);
        if w >= 400.0 && h >= 300.0 {
            app.ui_db.set_meta("win_w", &format!("{w:.0}"));
            app.ui_db.set_meta("win_h", &format!("{h:.0}"));
        }
    }
    app.ui_db.set_meta("win_max", if maxed { "1" } else { "0" });
}

/// 主题落地：界面 token、标准控件配色、系统标题栏三处一起切。
fn apply_theme(ui: &AppWindow, dark: bool) {
    ui.global::<Theme>().set_dark(dark);
    // ColorScheme 只有生成代码里的私有重导出，官方没有公开路径
    ui.global::<Palette>().set_color_scheme(if dark {
        sk::ColorScheme::Dark
    } else {
        sk::ColorScheme::Light
    });
    #[cfg(target_os = "windows")]
    windrop::set_dark_titlebar(windrop::hwnd_of(&ui.window()), dark);
}

// ───────────────────────── 多机执行的启动参数 ─────────────────────────

/// `--flag value` 的取值（取值不存在或是另一个开关时返回 None）。
fn arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == flag)?;
    let v = args.get(i + 1)?;
    if v.starts_with("--") {
        None
    } else {
        Some(v.clone())
    }
}

/// 判定是不是 worker 角色；是就返回主控地址。
///
/// 四种写法都认：`--worker 1.2.3.4:7878`、`--worker --connect 1.2.3.4:7878`、
/// 单独 `--connect 1.2.3.4:7878`、`--worker --connect auto`（广播自动找主控）。
/// 只写 `--worker` 不带地址时同样走自动发现。
fn worker_target() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let is_worker = args.iter().any(|a| a == "--worker") || args.iter().any(|a| a == "--connect");
    if !is_worker {
        return None;
    }
    // --worker 后面紧跟的裸地址
    if let Some(i) = args.iter().position(|a| a == "--worker") {
        if let Some(next) = args.get(i + 1) {
            if !next.starts_with("--") {
                return Some(next.clone());
            }
        }
    }
    Some(arg_value("--connect").unwrap_or_else(|| "auto".into()))
}

/// 接入口令。主控没给就用空串（不校验，仅限内网调试）。
fn token_of_args() -> String {
    arg_value("--token").unwrap_or_default()
}

/// 操作端模式：`--client 1.2.3.4:7878`。
///
/// 与 `--worker` 的区别是**角色**：worker 是纯算力（没有窗口、不碰库），
/// 操作端有完整界面、能提交和取消，只是队列归对端。同一台机器可以既当操作端
/// 又当 worker（开两个进程），但一个进程只能挑一边。
fn client_target() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--client")?;
    match args.get(i + 1) {
        // 只写 `--client` 不带地址：给个明确提示，别让它静默连 localhost
        Some(v) if !v.starts_with("--") => Some(v.clone()),
        _ => {
            eprintln!("--client 后面要跟调度中心地址，例如 --client 192.168.0.51:7878");
            None
        }
    }
}

/// 自动生成一个 6 位口令，避免「谁都能连上来领活」。用时间 + pid 混一下就行——
/// 这不是防破解，只是防同网段里另一个人的程序误连/乱连。
fn gen_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mut v = nanos.wrapping_mul(1_103_515_245).wrapping_add(pid * 2654435761);
    const ALPHA: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut out = String::new();
    for _ in 0..6 {
        v = v.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push(ALPHA[(v >> 33) as usize % ALPHA.len()] as char);
    }
    out
}

/// 主控监听端口。没给 `--listen` 就不开多机，单机行为与以前一模一样。
fn listen_port() -> Option<u16> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--listen")?;
    Some(
        args.get(i + 1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(remote::DEFAULT_PORT),
    )
}

fn main() -> Result<(), slint::PlatformError> {
    // worker 模式：只当执行端，不初始化界面、不打开数据库、不扫描 hip。
    // 判定放在最前面，连 Slint 都不碰（详见 docs/multi-machine.md）
    if let Some(addr) = worker_target() {
        let slots = arg_value("--slots")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(1);
        remote::run_worker_role(&addr, slots, &token_of_args());
    }

    // 调试用：打印本机的多机接入信息（IP / 端口 / 口令）后退出。真机联调时
    // 在 worker 机上跑它，比到处找 IP 快。
    if std::env::args().any(|a| a == "--net-info") {
        let port = listen_port().unwrap_or(remote::DEFAULT_PORT);
        let token = token_of_args();
        match remote::lan_ip() {
            Some(ip) => println!("本机局域网地址：{ip}"),
            None => println!("没检测到局域网地址（网线没插 / 只有回环）"),
        }
        println!("监听端口：{port}");
        println!(
            "口令：{}",
            if token.is_empty() {
                "（未设置，谁都能连）".to_string()
            } else {
                token.clone()
            }
        );
        println!(
            "其他机器运行：houdini-render-queue.exe --worker --connect {}:{port} --token {}",
            remote::lan_ip()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "<本机IP>".into()),
            if token.is_empty() { "<口令>" } else { &token }
        );
        return Ok(());
    }

    // 调试用：只打印 hip 版本识别结果并退出，不起界面
    if let Some(pos) = std::env::args().position(|a| a == "--probe-version") {
        let installs = houdini::detect_installs();
        let list: Vec<String> = installs.iter().map(|i| i.version.clone()).collect();
        println!("已安装: {list:?}");
        for p in std::env::args().skip(pos + 1) {
            let path = PathBuf::from(&p);
            let auto = houdini::detect_hip_version(&path);
            let m = auto
                .as_deref()
                .and_then(|v| houdini::match_install(&installs, v));
            println!(
                "{} -> 制作版本 {:?} -> 使用 {:?}",
                path.display(),
                auto,
                m.map(|i| installs[i].version.clone())
            );
        }
        return Ok(());
    }

    // 调试：只打印枚举到的系统字体并退出（排查「某个字体选了没反应」用）
    if std::env::args().any(|a| a == "--list-fonts") {
        let fams = fonts::families();
        println!("共 {} 项（含「系统默认」）", fams.len());
        for (i, f) in fams.iter().enumerate() {
            println!("{i:>3}  {}  [{}]", f.label, f.id);
        }
        return Ok(());
    }

    let ui = AppWindow::new()?;
    // 顶栏铭牌下的版本号：单一来源是 Cargo.toml 的 version，改版本只改那一处
    ui.set_app_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    // 操作端：藏掉调度参数（并发 / 重试），它们归对端管
    ui.set_is_client(client_target().is_some());

    let installs = houdini::detect_installs();

    let ui_db = Db::open().unwrap_or_else(|e| {
        eprintln!("数据库不可用: {e}");
        panic!("{e}")
    });
    let engine_db = Db::open().unwrap_or_else(|e| {
        eprintln!("数据库不可用: {e}");
        panic!("{e}")
    });

    // 老库迁移：任务 id 补上 `@主机名`（多操作端靠它区分提交者与主键）。
    // 必须跑在读队列之前，否则下面读出来的还是旧 id。
    engine_db.migrate_job_owner(&my_host());

    // 启动时逐个 hip 认一遍制作版本；没被手动锁定的工程顺手修正到正确安装
    let mut projects = ui_db.load_projects();
    apply_project_order(&ui_db, &mut projects);
    ensure_unique_hip_tones(&mut projects);
    for p in projects.iter_mut() {
        p.auto_version = houdini::detect_hip_version(&p.hip);
        if !p.pinned {
            if let (Some(i), _) = resolve_install(&installs, 0, p.auto_version.as_deref()) {
                let inst = &installs[i];
                if p.hython != inst.hython {
                    p.hython = inst.hython.clone();
                }
                p.houdini = inst.version.clone();
            }
        }
    }
    let target = client_target();
    let jobs: Vec<JobSpec> = if target.is_some() {
        // 操作端不读本地队列：队列的唯一来源是对端的快照。读出来只会出现
        // 「界面上有一批本机旧任务、对端根本不知道」的分叉
        Vec::new()
    } else {
        engine_db
            .load_jobs()
            .into_iter()
            .map(|(s, _, _)| s)
            .collect()
    };
    let ranges = if target.is_some() {
        HashMap::new()
    } else {
        load_ranges(&ui_db)
    };

    // 执行区「分组」开关：默认关（只有配色），用户开过一次就记住
    let queue_grouped = ui_db
        .get_meta("queue_group")
        .map(|v| v == "1")
        .unwrap_or(false);
    ui.set_queue_grouped(queue_grouped);

    // 多机执行：默认不开。设备面板里一键开启（不用记命令行参数）；带 `--listen`
    // 启动则自动开。口令没给就自动生成一个，避免同网段的人随手连上来领活。
    let multi: Rc<RefCell<Option<Arc<remote::Hub>>>> = Rc::new(RefCell::new(None));

    // 「本机加入渲染队列」默认值：
    // - 操作端：库里记的偏好，默认 false（它过去 slots=0 不干活，保持升级前后一致）；
    // - 调度中心 / 单机：库里记的偏好，默认 true。
    // 三种角色都认库里的值。这个开关只回答「本机出不出算力」，用户关掉就该记住，
    // 回到单机也一样 —— 面板上有提示、点「开始」时还会再警告一次，不会悄悄卡住。
    let join_pool = {
        let saved = ui_db.get_meta("join_pool").map(|v| v == "1");
        saved.unwrap_or(target.is_none())
    };

    let (evt_tx, evt_rx) = mpsc::channel::<Event>();
    let back = match &target {
        Some(addr) => {
            let c = client::Client::start(addr.clone(), token_of_args(), my_host(), evt_tx.clone());
            Backend::Net(c)
        }
        None => {
            let engine = Engine::spawn(evt_tx.clone(), engine_db);
            if !jobs.is_empty() {
                engine.send(Cmd::SetJobs(jobs.clone()));
            }
            Backend::Local(engine)
        }
    };

    let app = Rc::new(RefCell::new(App {
        projects,
        visible: Vec::new(),
        node_rows: Rc::new(VecModel::from(Vec::<OutNode>::new())),
        shot_rows: Rc::new(VecModel::from(Vec::<Shot>::new())),
        proj_drag: None,
        task_drag: None,
        jobs,
        views: Vec::new(),
        workers: Vec::new(),
        queued: HashMap::new(),
        ranges,
        draft: None,
        last_range_err: None,
        search: String::new(),
        filter: 0,
        only_unadded: false,
        queue_grouped,
        log: Vec::new(),
        log_dirty: true,
        installs,
        hud_index: 0,
        concurrency: 1,
        retries: 2,
        last_sig: String::new(),
        drag_hover: false,
        back,
        multi: multi.clone(),
        join_pool,
        local_worker: Rc::new(RefCell::new(None)),
        peer_addr: target.clone(),
        link: LinkState {
            // 操作端启动时先显示「连接中」，连上后由 Event::Link 改写
            connected: false,
            peer: target.clone().unwrap_or_default(),
            why: if target.is_some() {
                "正在连接…".into()
            } else {
                String::new()
            },
        },
        submit_buf: Vec::new(),
        ui_db,
        evt_tx: evt_tx.clone(),
        autorun: std::env::args().any(|a| a == "--run"),
    }));

    {
        let mut a = app.borrow_mut();
        let n = a.installs.len();
        push_log(
            &mut a,
            format!("{}  就绪：探测到 {} 个 Houdini 安装", pyproc::now_hms(), n),
        );
    }

    let multi_port = listen_port().unwrap_or(remote::DEFAULT_PORT);
    let multi_token = {
        let t = token_of_args();
        if !t.is_empty() {
            t
        } else {
            // 口令要跨重启固定：每次开程序都换一个的话，worker 那边存的旧口令
            // 会被判成「口令不对」直接退出，主控一重启整批机器全掉线。
            let saved = app.borrow().ui_db.get_meta("multi_token").unwrap_or_default();
            if !saved.is_empty() {
                saved
            } else {
                let t = gen_token();
                app.borrow().ui_db.set_meta("multi_token", &t);
                t
            }
        }
    };
    ui.set_multi_on(false);
    ui.set_device_hint(
        "多机未开启：点「开启多机」，其他机器即可接入（默认端口 7878）".into(),
    );

    /// 把「本机加入渲染队列」的当前状态刷到界面。
    ///
    /// 三处会变：开关本身、多机开/关（决定这个开关能不能动）、并发（槽位数）。
    /// 各写一遍必然分叉，所以统一从这里出。
    fn refresh_join_ui(
        ui: &AppWindow,
        app: &Rc<RefCell<App>>,
        multi: &Rc<RefCell<Option<Arc<remote::Hub>>>>,
    ) {
        let a = app.borrow();
        let multi_on = multi.borrow().is_some();
        // 这个开关只回答一个问题：本机出不出算力。任何时候都能切，不受多机开关影响。
        // 唯一的例外是操作端还没连上调度中心——那时起不出 worker，切了也是假的。
        let available = !a.back.is_client() || a.peer_addr.is_some();
        ui.set_join_pool(a.join_pool);
        ui.set_join_pool_available(available);
        let hint = if !available {
            "还没连上调度中心，本机暂时无法接入".to_string()
        } else if !a.join_pool {
            if multi_on || a.back.is_client() {
                "未加入：只提交任务，不参与渲染".to_string()
            } else {
                "未加入：本机不出算力，任务会一直停在排队".to_string()
            }
        } else if a.installs.is_empty() {
            "已加入：本机没检测到 Houdini，只能接安装版本匹配的任务".to_string()
        } else if multi_on || a.back.is_client() {
            format!("已加入：{} 槽，其他机器会把帧派过来", a.concurrency)
        } else {
            format!("已加入：{} 槽（单机）", a.concurrency)
        };
        ui.set_join_pool_hint(hint.into());
    }

    // 一个闭包统管开关：落库 → 切执行侧 → 刷新界面。
    let apply_join: Rc<dyn Fn(bool)> = {
        let ui_weak = ui.as_weak();
        let app = app.clone();
        let multi = multi.clone();
        let token = token_of_args();
        Rc::new(move |on: bool| {
            let (is_client, peer, n) = {
                let a = app.borrow();
                (a.back.is_client(), a.peer_addr.clone(), a.concurrency as u32)
            };
            // 只在真的切换时落库。启动恢复也要走这个闭包（操作端得把 worker 起起来），
            // 但那时 join_pool 已经等于 on——若无条件写库，单机模式启动一次就会把
            // 「调度中心上次关掉本机算力」的偏好刷回 1。
            if app.borrow().join_pool != on {
                let a = app.borrow();
                a.ui_db.set_meta("join_pool", if on { "1" } else { "0" });
            }
            app.borrow_mut().join_pool = on;

            if is_client {
                // 操作端的 `Backend::Net` 没有引擎：本机想干活只能以 worker 身份
                // 连同一个主控。派活、回报、掉线退回全走现成链路，一行不用改。
                let slot = app.borrow().local_worker.clone();
                let mut slot = slot.borrow_mut();
                if on {
                    if slot.is_none() {
                        if let Some(addr) = peer.clone() {
                            *slot = Some(remote::LocalWorker::spawn(&addr, n, &token, &my_host()));
                        }
                    } else if let Some(w) = slot.as_ref() {
                        w.set_slots(n);
                    }
                } else if let Some(w) = slot.take() {
                    w.stop();
                }
            } else {
                // 调度中心 / 单机：关掉本机 lane，活就只派远端
                app.borrow().back.send(Cmd::SetLocalJoin(on));
            }

            if let Some(ui) = ui_weak.upgrade() {
                refresh_join_ui(&ui, &app, &multi);
                // 本机那一行要立刻变成「未参与」/「本地」
                rebuild_devices(&ui, &app.borrow());
            }
            push_log(
                &mut app.borrow_mut(),
                format!(
                    "{}  {}",
                    pyproc::now_hms(),
                    if on {
                        "本机已加入渲染队列"
                    } else {
                        "本机已退出渲染队列"
                    }
                ),
            );
        })
    };

    let start_multi: Rc<dyn Fn()> = {
        let ui_weak = ui.as_weak();
        let app = app.clone();
        let multi = multi.clone();
        let token = multi_token.clone();
        Rc::new(move || {
            if multi.borrow().is_some() {
                return;
            }
            // 操作端自己不是调度中心：它连的那台才管 worker 池。
            // 在这边再开一个监听只会变成第二套队列，两边各跑各的
            if app.borrow().back.is_client() {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_multi_on(false);
                    ui.set_device_hint("操作端不提供多机监听，开关在调度中心那台".into());
                }
                push_log(
                    &mut app.borrow_mut(),
                    format!(
                        "{}  这台是操作端，不能开启多机：请在调度中心那台打开设备面板里的「开启多机」",
                        pyproc::now_hms()
                    ),
                );
                return;
            }
            match remote::Hub::start(multi_port, &token) {
                Ok((hub, hrx)) => {
                    app.borrow().back.send(Cmd::AttachHub(hub.clone(), hrx));
                    *multi.borrow_mut() = Some(hub.clone());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_multi_on(true);
                        ui.set_device_hint(
                            format!("监听 0.0.0.0:{multi_port} · worker：{}", hub.join_hint())
                                .into(),
                        );
                        // 多机开关只影响「有没有别人能接活」，本机那个开关一直可动；
                        // 这里刷一次是因为提示文案要跟着变（单机 / 已接入）
                        refresh_join_ui(&ui, &app, &multi);
                    }
                    push_log(
                        &mut app.borrow_mut(),
                        format!(
                            "{}  多机已开启：端口 {multi_port}，口令 {token}（设备面板里能复制接入命令）",
                            pyproc::now_hms()
                        ),
                    );
                }
                Err(e) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_device_hint(format!("端口 {multi_port} 打不开：{e}").into());
                    }
                    push_log(
                        &mut app.borrow_mut(),
                        format!("{}  多机监听失败（端口 {multi_port}）：{e}", pyproc::now_hms()),
                    );
                }
            }
        })
    };

    let stop_multi: Rc<dyn Fn()> = {
        let ui_weak = ui.as_weak();
        let app = app.clone();
        let multi = multi.clone();
        Rc::new(move || {
            let Some(hub) = multi.borrow_mut().take() else {
                return;
            };
            hub.stop();
            app.borrow().back.send(Cmd::DetachHub);
            // 回到单机，本机就是唯一算力。这里**不替用户改开关**（开关归用户），
            // 但本机没加入的话得说清楚，否则看起来像程序卡死。
            if !app.borrow().join_pool {
                push_log(
                    &mut app.borrow_mut(),
                    format!(
                        "{}  注意：本机未加入渲染队列，单机模式下任务不会开始",
                        pyproc::now_hms()
                    ),
                );
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_multi_on(false);
                ui.set_device_hint("多机未开启：点「开启多机」重新接入".into());
                // 关多机 = 回单机：本机 lane 是唯一算力，开关自动回到「已加入」
                refresh_join_ui(&ui, &app, &multi);
            }
            push_log(
                &mut app.borrow_mut(),
                format!("{}  多机已关闭（对方会自己重连，但不会再被接进来）", pyproc::now_hms()),
            );
        })
    };

    // `--listen` 给了就启动即开，保持脚本化用法。
    // 操作端不听端口：它的 worker 池在对端，这边再开一个就是第二套队列
    if listen_port().is_some() {
        if target.is_some() {
            push_log(
                &mut app.borrow_mut(),
                format!(
                    "{}  这台是操作端（--client），--listen 已忽略：多机开关在调度中心那台",
                    pyproc::now_hms()
                ),
            );
        } else {
            start_multi();
        }
    }

    // 恢复「本机加入渲染队列」：操作端在这里把 worker 连接起起来；
    // 本地角色把引擎的本地 lane 对齐到开关值（单机时是恒开的，等于没动）。
    {
        let on = app.borrow().join_pool;
        apply_join(on);
    }

    {
        let mut a = app.borrow_mut();
        rebuild_shots(&ui, &mut a);
        // 节点表界面和 Rust 侧共用同一份模型，之后只改行不换模型
        ui.set_nodes(ModelRc::from(a.node_rows.clone()));
        rebuild_nodes(&ui, &mut a);
        rebuild_queue(&ui, &a);
        flush_log(&ui, &mut a);
    }

    // 主题：默认暗色，记住上次的选择
    let force_light = std::env::args().any(|a| a == "--light");
    let dark = {
        let a = app.borrow();
        let saved = a.ui_db.get_meta("theme").map(|v| v != "light").unwrap_or(true);
        if force_light { false } else { saved }
    };
    apply_theme(&ui, dark);

    // 字体列表：启动时枚举一次本机系统字体（上百款），下拉框和回调共用这一份
    let picker = Rc::new(RefCell::new(FontPicker::new(fonts::families())));

    // 字体设置：从库里恢复，下拉框与全局 Fonts 一起初始化
    {
        let (fi, si) = {
            let a = app.borrow();
            let read = |k: &str, default: usize| {
                a.ui_db
                    .get_meta(k)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(default)
            };
            // 字体按族名恢复：枚举结果的条数因机器而异，存下标换了机器就会指到别的字体上。
            // 老库只有 font_family_index，读不到族名时退回下标（随后的写回就是迁移）
            let by_name = a.ui_db.get_meta("font_family_name").and_then(|n| {
                picker
                    .borrow()
                    .all
                    .iter()
                    .position(|f| f.id.eq_ignore_ascii_case(&n))
            });
            let family = by_name.unwrap_or_else(|| read("font_family_index", 0));
            (
                family.min(picker.borrow().all.len() - 1),
                read("font_size_index", 1).min(FONT_SCALES.len() - 1),
            )
        };
        let sizes: Vec<slint::SharedString> = FONT_SIZE_LABELS.iter().map(|s| (*s).into()).collect();
        ui.set_font_size_labels(ModelRc::new(VecModel::from(sizes)));
        ui.set_font_size_index(si as i32);
        {
            let mut p = picker.borrow_mut();
            p.current = fi;
            p.refresh(&ui);
        }
        apply_fonts(&ui, &picker.borrow().all, fi, si);
        // 字号倍率此刻才落到界面：两块画布的行高按新档重算，否则卡片和几何对不上
        refit_row_geometry(&ui, &mut app.borrow_mut());
        // 迁移：这次解析出的族名写回库，下次就不必再猜下标
        {
            let a = app.borrow();
            let p = picker.borrow();
            a.ui_db.set_meta("font_family_name", &p.all[fi].id);
            a.ui_db.set_meta("font_family_index", &fi.to_string());
        }
        // 调试：--set-font <字体序号> <字号序号> 直接切换并落库（序号同 --list-fonts）
        let args: Vec<String> = std::env::args().collect();
        if let Some(pos) = args.iter().position(|a| a == "--set-font") {
            let mut p = picker.borrow_mut();
            let nf = args
                .get(pos + 1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(fi)
                .min(p.all.len() - 1);
            let ns = args
                .get(pos + 2)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(si)
                .min(FONT_SCALES.len() - 1);
            p.current = nf;
            p.refresh(&ui);
            ui.set_font_size_index(ns as i32);
            apply_fonts(&ui, &p.all, nf, ns);
            drop(p);
            refit_row_geometry(&ui, &mut app.borrow_mut());
            let mut p = picker.borrow_mut();
            let a = app.borrow();
            a.ui_db.set_meta("font_family_name", &p.all[nf].id);
            a.ui_db.set_meta("font_family_index", &nf.to_string());
            a.ui_db.set_meta("font_size_index", &ns.to_string());
        }
        if std::env::args().any(|a| a == "--font-panel") {
            ui.set_font_panel_open(true);
        }
        // 调试：--font-filter <词> 预置字体搜索词（验证过滤逻辑，省得手点输入框）
        if let Some(pos) = args.iter().position(|a| a == "--font-filter") {
            if let Some(word) = args.get(pos + 1) {
                let mut p = picker.borrow_mut();
                p.filter = word.clone();
                p.recompute();
                ui.set_font_filter(word.as_str().into());
                p.refresh(&ui);
            }
        }
    }

    // 命令行导入：--add <hip 或目录>
    let auto: Vec<PathBuf> = {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut v = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--add" && i + 1 < args.len() {
                v.push(PathBuf::from(&args[i + 1]));
                i += 2;
            } else {
                i += 1;
            }
        }
        v
    };
    if !auto.is_empty() {
        let mut a = app.borrow_mut();
        add_paths(&ui, &mut a, auto);
        flush_log(&ui, &mut a);
    }
    // 调试用：--set-version <下拉下标> 直接切换当前工程的 Houdini 版本
    if let Some(pos) = std::env::args().position(|a| a == "--set-version") {
        if let Some(sel) = std::env::args()
            .nth(pos + 1)
            .and_then(|s| s.parse::<i32>().ok())
        {
            let mut a = app.borrow_mut();
            set_project_version(&ui, &mut a, sel);
            flush_log(&ui, &mut a);
        }
    }
    if app.borrow().autorun && app.borrow().projects.iter().all(|p| !p.loading) {
        let mut a = app.borrow_mut();
        a.autorun = false;
        queue_everything(&mut a);
        a.back.send(Cmd::Start);
        flush_log(&ui, &mut a);
    }

    // ── 回调接线 ──

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_add_files(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .add_filter("Houdini 工程", &["hip", "hipnc"])
                .set_title("选择 hip 文件（文件夹请直接拖进窗口）")
                .pick_files();
            if let Some(files) = picked {
                let mut a = app.borrow_mut();
                add_paths(&ui, &mut a, files);
                flush_log(&ui, &mut a);
            }
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_drop_transfer(move |data| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let paths: Vec<PathBuf> = data
                .file_paths()
                .map(|it| it.map(|p| p.to_path_buf()).collect())
                .unwrap_or_default();
            if paths.is_empty() {
                let mut a = app.borrow_mut();
                push_log(&mut a, format!("{}  拖入的内容里没有文件路径", pyproc::now_hms()));
                flush_log(&ui, &mut a);
                return;
            }
            let mut a = app.borrow_mut();
            add_paths(&ui, &mut a, paths);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_shot_selected(move |i| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_current_shot(i);
            let mut a = app.borrow_mut();
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_remove_project(move |i| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            remove_project(&ui, &mut a, i.max(0) as usize);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_shot_drag_start(move |i| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            begin_project_drag(&ui, &mut a, i.max(0) as usize);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_shot_drag_move(move |i, delta, step| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            project_drag_move(&ui, &mut a, i.max(0) as usize, delta, step);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_shot_drag_end(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            end_project_drag(&ui, &mut a);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_node(move |i| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            toggle_node(&ui, &mut a, i as usize);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_select_all(move |on| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            select_all(&ui, &mut a, on);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        // 打字中：只记草稿 + 决定红框，绝不写库/重建/报错
        ui.on_range_edited(move |i, text| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            edit_range_draft(&ui, &mut a, i as usize, text.to_string());
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        // 回车 / 失焦：到这里才真正解析、写库、进队列
        ui.on_range_committed(move |i, text| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            commit_range(&ui, &mut a, i as usize, text.to_string());
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_reanalyze(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            reanalyze(&ui, &mut a);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_search_changed(move |t| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            a.search = t.to_string();
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_filter_changed(move |f| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_filter_index(f);
            let mut a = app.borrow_mut();
            a.filter = f;
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_unadded(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            a.only_unadded = !a.only_unadded;
            let v = a.only_unadded;
            ui.set_only_unadded(v);
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        // 执行区「分组」开关：只切标题行，不动队列顺序，所以不需要重排或下发给引擎
        ui.on_toggle_queue_group(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let on = !a.queue_grouped;
            a.queue_grouped = on;
            ui.set_queue_grouped(on);
            a.ui_db.set_meta("queue_group", if on { "1" } else { "0" });
            // 分组标题要占 23px，行几何跟着变——不重建的话卡片会压住标题行
            rebuild_queue(&ui, &a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_all(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            // 改了帧范围又直接点「开始」：先把草稿提交，再下发 Start
            flush_draft(&ui, &mut a);
            // 本机不出力、远端也没人：这一下点下去什么都不会发生，先说清楚
            if !a.join_pool && !a.back.is_client() && !a.workers.iter().any(|w| w.online) {
                push_log(
                    &mut a,
                    format!(
                        "{}  本机未加入渲染队列，也没有其他机器在线：任务会停在排队",
                        pyproc::now_hms()
                    ),
                );
            }
            flush_log(&ui, &mut a);
            a.back.send(Cmd::Start);
        });
    }
    {
        let app = app.clone();
        ui.on_pause_all(move || {
            let a = app.borrow();
            a.back.send(Cmd::Pause);
        });
    }
    {
        let app = app.clone();
        ui.on_cancel_all(move || {
            let a = app.borrow();
            a.back.send(Cmd::CancelAll);
        });
    }
    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_clear_finished(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            // 以引擎推回来的快照为准：把已结束（完成/失败/跳过/取消）的任务
            // 同时从本地任务表里摘掉，再整体下发给引擎。
            // 之前只摘本地列表、不发 SetJobs，引擎那边还留着这些任务，
            // 界面上看不出任何变化 —— 这就是「清空完成」点了没反应的原因。
            let finished: std::collections::HashSet<String> = a
                .views
                .iter()
                .filter(|v| JobStatus::parse(&v.status).is_finished())
                .map(|v| v.id.clone())
                .collect();
            if a.back.is_client() {
                // 操作端只清自己的：别人的已完成任务由它的提交者收尾
                let mine: Vec<String> = a
                    .views
                    .iter()
                    .filter(|v| finished.contains(&v.id) && a.back.mine(&v.owner))
                    .map(|v| v.id.clone())
                    .collect();
                let n = mine.len();
                if n > 0 {
                    if let Some(c) = a.back.client() {
                        c.remove(mine);
                    }
                    push_log(&mut a, format!("已请求清空 {n} 个已结束的任务"));
                } else {
                    push_log(&mut a, "执行区里没有本机提交的已结束任务".into());
                }
                flush_log(&ui, &mut a);
                return;
            }
            let before = a.jobs.len();
            a.jobs.retain(|j| !finished.contains(&j.id));
            let removed = before - a.jobs.len();
            if removed > 0 {
                sync_jobs(&mut a);
                push_log(&mut a, format!("已清空 {removed} 个已结束的任务"));
            } else {
                push_log(&mut a, "执行区里没有已结束的任务".into());
            }
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_restart_all(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if a.jobs.is_empty() && a.views.is_empty() {
                push_log(&mut a, "执行区是空的，没有可重跑的任务".into());
            } else {
                // 帧进度、重试次数由引擎一起清掉，清完立刻开始跑
                a.back.send(Cmd::RestartAll);
            }
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_cancel(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let id = id.to_string();
            let running = a
                .views
                .iter()
                .find(|v| v.id == id)
                .map(|v| v.status == JobStatus::Running.label())
                .unwrap_or(false);
            if running {
                a.back.send(Cmd::CancelOne(id));
            } else {
                remove_job(&mut a, &id);
                sync_jobs(&mut a);
                rebuild_nodes(&ui, &mut a);
            }
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_drag_start(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            begin_task_drag(&ui, &mut a, id.as_str());
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_drag_move(move |i, delta, step| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            task_drag_move(&ui, &mut a, i.max(0) as usize, delta, step);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_drag_end(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            end_task_drag(&ui, &mut a);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_up(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let id = id.to_string();
            if a.back.is_client() {
                // 操作端不自己重排：顺序在对端，发一个「上移一格」的请求，
                // 界面等下一份快照自然就变了
                if let Some(c) = a.back.client() {
                    c.move_job(id, -1);
                }
            } else if let Some(i) = a.jobs.iter().position(|j| j.id == id) {
                if i > 0 {
                    a.jobs.swap(i, i - 1);
                    sync_jobs(&mut a);
                }
            }
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_task_down(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let id = id.to_string();
            if a.back.is_client() {
                if let Some(c) = a.back.client() {
                    c.move_job(id, 1);
                }
            } else if let Some(i) = a.jobs.iter().position(|j| j.id == id) {
                if i + 1 < a.jobs.len() {
                    a.jobs.swap(i, i + 1);
                    sync_jobs(&mut a);
                }
            }
            rebuild_nodes(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_export_log(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let body = {
                let a = app.borrow();
                a.log.join("\r\n")
            };
            if let Some(path) = rfd::FileDialog::new()
                .set_file_name("houdini-render-queue.log")
                .add_filter("日志", &["log", "txt"])
                .save_file()
            {
                let ok = std::fs::write(&path, body).is_ok();
                let mut a = app.borrow_mut();
                push_log(
                    &mut a,
                    format!(
                        "{}  日志{}：{}",
                        pyproc::now_hms(),
                        if ok { "已导出" } else { "导出失败" },
                        path.display()
                    ),
                );
                rebuild_shots(&ui, &mut a);
                flush_log(&ui, &mut a);
            }
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_version_changed(move |sel| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            set_project_version(&ui, &mut a, sel);
            flush_log(&ui, &mut a);
        });
    }

    {
        let app = app.clone();
        ui.on_concurrency_changed(move |n| {
            let mut a = app.borrow_mut();
            // 界面传的是真实并发数（不是下拉下标），1/4/6/8 这类不连续的值才对得上
            a.concurrency = (n.max(0) as usize).max(1);
            a.back.send(Cmd::SetConcurrency(a.concurrency));
            // 本机以 worker 身份参与时，槽位就是这个数（操作端模式下起的那条连接）
            let lw = a.local_worker.clone();
            if let Some(w) = lw.borrow().as_ref() {
                w.set_slots(a.concurrency as u32);
            }
        });
    }

    {
        let app = app.clone();
        ui.on_retry_changed(move |i| {
            let mut a = app.borrow_mut();
            a.retries = i.max(0) as u32;
            a.back.send(Cmd::SetRetries(a.retries));
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_theme(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let dark = !ui.global::<Theme>().get_dark();
            apply_theme(&ui, dark);
            let a = app.borrow();
            a.ui_db.set_meta("theme", if dark { "dark" } else { "light" });
        });
    }

    {
        let app = app.clone();
        ui.on_toggle_devices(move || {
            // 面板要显示最新状态：让引擎推一份快照过来
            app.borrow().back.send(Cmd::RefreshWorkers);
        });
    }

    {
        let app = app.clone();
        ui.on_worker_slots(move |id, n| {
            // 界面只报「按了 + 或 -」后的目标值，状态全在引擎侧，面板靠快照刷新
            app.borrow()
                .back
                .send(Cmd::WorkerSlots(id.max(0) as usize, n.clamp(1, 16) as u32));
        });
    }

    {
        let app = app.clone();
        ui.on_worker_pause(move |id, paused| {
            app.borrow()
                .back
                .send(Cmd::WorkerPause(id.max(0) as usize, paused));
        });
    }

    {
        // 设备面板上的「本机加入渲染队列」。界面那边只翻属性，真正的起停在这里——
        // 起 worker 连接 / 切本地 lane 都要碰运行时，Slint 侧做不了。
        let ui_weak = ui.as_weak();
        let apply = apply_join.clone();
        ui.on_toggle_join_pool(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            // 置灰时也点得动（Chip 没有 disabled 态），这里再挡一次
            if !ui.get_join_pool_available() {
                return;
            }
            apply(!ui.get_join_pool());
        });
    }

    {
        // 设备面板上的「开启 / 关闭多机」。不用记命令行参数：端口和口令都在 Rust 侧
        let ui_weak = ui.as_weak();
        let start = start_multi.clone();
        let stop = stop_multi.clone();
        ui.on_toggle_multi(move || {
            let on = ui_weak.upgrade().map(|u| u.get_multi_on()).unwrap_or(false);
            if on {
                stop();
            } else {
                start();
            }
        });
    }

    {
        let app = app.clone();
        ui.on_task_sequential(move |id| {
            let mut a = app.borrow_mut();
            if a.back.is_client() {
                // 操作端的 app.jobs 是空的：当前值只能从快照里读
                let cur = a
                    .views
                    .iter()
                    .find(|v| v.id == id.as_str())
                    .map(|v| v.sequential)
                    .unwrap_or(false);
                a.back.send(Cmd::SetJobSequential(id.to_string(), !cur));
                return;
            }
            let Some(j) = a.jobs.iter_mut().find(|j| j.id == id.as_str()) else {
                return;
            };
            j.sequential = !j.sequential;
            let seq = j.sequential;
            a.back.send(Cmd::SetJobSequential(id.to_string(), seq));
        });
    }

    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        let picker = picker.clone();
        ui.on_font_changed(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let si = (ui.get_font_size_index().max(0) as usize).min(FONT_SCALES.len() - 1);
            let mut p = picker.borrow_mut();
            // 下拉里没选中项（过滤后为空）时沿用原来的字体，别把界面清成默认
            let real = usize::try_from(ui.get_font_family_index())
                .ok()
                .and_then(|i| p.shown.get(i).copied())
                .unwrap_or(p.current);
            p.current = real;
            apply_fonts(&ui, &p.all, real, si);
            let mut a = app.borrow_mut();
            refit_row_geometry(&ui, &mut a);
            a.ui_db.set_meta("font_family_name", &p.all[real].id);
            a.ui_db.set_meta("font_family_index", &real.to_string());
            a.ui_db.set_meta("font_size_index", &si.to_string());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let picker = picker.clone();
        ui.on_font_filter_changed(move |f| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut p = picker.borrow_mut();
            p.filter = f.to_string();
            p.recompute();
            p.refresh(&ui);
        });
    }

    // ── 事件泵 ──
    let timer = slint::Timer::default();
    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        let rx = evt_rx;
        let mut drop_tried = false;
        let mut drop_ready = false;
        // 双击计数器：坐标相同的两次双击也要各自触发一次刷新
        let mut dbl_tick: i32 = 0;
        // 鼠标按下计数器：输入框靠它判断用户是否点到了框外，从而主动失焦提交
        let mut press_tick: i32 = 0;
        // 自检：--drop-test <路径> 会在挂好接收器后自己投一次拖放
        let mut drop_test: Option<PathBuf> = std::env::args()
            .skip_while(|a| a != "--drop-test")
            .nth(1)
            .map(PathBuf::from);
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                let mut a = app.borrow_mut();

                // 窗口建好后挂上接收器（HWND 在 show 之后才可用）。只尝试一次，失败就明确报出来
                if !drop_tried {
                    let hwnd = windrop::hwnd_of(&ui.window());
                    if hwnd != 0 {
                        drop_tried = true;
                        let rep = windrop::install(hwnd);
                        drop_ready = rep.ok();
                        // 窗口刚建好，补一次标题栏配色
                        windrop::set_dark_titlebar(hwnd, ui.global::<Theme>().get_dark());
                        // 大图标（任务栏/Alt+Tab）winit 不管，自己从 exe 资源补上
                        windrop::set_big_icon(hwnd);
                        if drop_ready {
                            push_log(
                                &mut a,
                                format!("{}  文件拖放已就绪 · {}", pyproc::now_hms(), rep.describe()),
                            );
                        } else {
                            push_log(
                                &mut a,
                                format!(
                                    "{}  文件拖放没装上 · {}（可用 + 按钮或命令行 --add 导入）",
                                    pyproc::now_hms(),
                                    rep.describe()
                                ),
                            );
                        }
                        if drop_ready {
                            if let Some(p) = drop_test.take() {
                                let ok = windrop::post_drop(hwnd, &[p.clone()]);
                                push_log(
                                    &mut a,
                                    format!(
                                        "{}  自检：模拟拖入 {} → {}",
                                        pyproc::now_hms(),
                                        p.display(),
                                        if ok { "已投递" } else { "投递失败" }
                                    ),
                                );
                            }
                        }
                    }
                }

                // 拖入悬停提示
                let hov = windrop::is_hovering();
                if hov != a.drag_hover {
                    a.drag_hover = hov;
                    ui.set_drag_hover(hov);
                }

                // 原生拖入的路径（Slint 的 DropArea 收不到系统拖放，见 windrop 模块说明）
                let dropped = windrop::take_dropped();
                if !dropped.is_empty() {
                    add_paths(&ui, &mut a, dropped);
                }

                // 双击输入框 → 整段选中。TextInput 原生双击只按词选（"1-240" 会被拆成两段），
                // 所以窗口过程自己数双击，这里把物理坐标折成逻辑像素再喂给界面
                if let Some((px, py)) = windrop::take_double_click() {
                    let s = ui.window().scale_factor();
                    let s = if s > 0.1 { s } else { 1.0 };
                    let fa = ui.global::<FieldActions>();
                    fa.set_x((px as f32 / s).round() as i32);
                    fa.set_y((py as f32 / s).round() as i32);
                    dbl_tick = dbl_tick.wrapping_add(1);
                    fa.set_tick(dbl_tick);
                }

                // 任意鼠标按下（含空白处、按钮、标题栏）都通知界面：正在编辑的帧范围
                // 输入框若发现按点在自己的矩形之外，就 clear-focus 走失焦提交。
                // 点在输入框内部不触发，保留选字/改光标/拖动选择。
                if let Some((px, py)) = windrop::take_press() {
                    let s = ui.window().scale_factor();
                    let s = if s > 0.1 { s } else { 1.0 };
                    let fa = ui.global::<FieldActions>();
                    fa.set_press_x((px as f32 / s).round() as i32);
                    fa.set_press_y((py as f32 / s).round() as i32);
                    press_tick = press_tick.wrapping_add(1);
                    fa.set_press_tick(press_tick);
                }

                let mut queue_changed = false;
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        Event::Log(l) => push_log(&mut a, l),
                        Event::Workers(views) => {
                            if let Some(h) = a.multi.borrow().as_ref() {
                                h.push_workers(views.clone());
                            }
                            a.workers = views;
                            rebuild_devices(&ui, &a);
                        }
                        Event::Link {
                            connected,
                            peer,
                            why,
                        } => {
                            a.link = LinkState {
                                connected,
                                peer: peer.clone(),
                                why,
                            };
                            rebuild_queue(&ui, &a);
                        }
                        Event::Queue(views) => {
                            let sig = signature(&views);
                            a.queued = views
                                .iter()
                                .map(|v| (v.id.clone(), JobStatus::parse(&v.status)))
                                .collect();
                            a.views = views;
                            // 拖动排序中队列条数变了（任务被撤 / 完成被清掉）：卡片组件会被
                            // 整体重建，按住的那只手再也等不到 up 事件。这里主动收尾，
                            // 否则那张卡会一直停在「抬起」状态、后面也拖不动
                            if let Some(d) = a.task_drag.as_ref() {
                                let gone = !a.views.iter().any(|v| v.id == d.id);
                                // 拖动期间顺序是冻结的，所以 from 那一格应该还是这张任务。
                                // 不是了说明对端重排过（操作端），落位下标全失效，收尾
                                let moved = a.views.get(d.from).map(|v| v.id != d.id).unwrap_or(true);
                                if gone || moved || a.views.len() != d.total {
                                    a.task_drag = None;
                                    finish_drag_ui(&ui);
                                }
                            }
                            // 操作端：把服务端那份规范写法回填到「帧范围」，
                            // 否则节点表显示的是本地默认范围，和实际在跑的对不上
                            if a.back.is_client() {
                                let fills: Vec<(String, FrameSet)> = a
                                    .views
                                    .iter()
                                    .filter(|v| a.back.mine(&v.owner) && !v.spec_frames.is_empty())
                                    .filter_map(|v| {
                                        FrameSet::parse(&v.spec_frames)
                                            .ok()
                                            .map(|f| (v.id.clone(), f))
                                    })
                                    .collect();
                                for (id, f) in fills {
                                    a.ranges.insert(id, f);
                                }
                            }
                            queue_changed = true;
                            let node_state_changed = sig != a.last_sig;
                            a.last_sig = sig;
                            rebuild_queue(&ui, &a);
                            // 推给操作端：它们没有自己的队列，界面全靠这份快照。
                            // Hub 内部按 100ms 合并，这里每帧调用也不会打爆网段。
                            if let Some(h) = a.multi.borrow().as_ref() {
                                let running = a
                                    .views
                                    .iter()
                                    .any(|v| v.status == JobStatus::Running.label());
                                h.push_snapshot(&a.views, running);
                            }
                            if node_state_changed {
                                // 行集合不变时逐行对齐就够了；几千个节点整表重建会卡住界面
                                if a.only_unadded {
                                    rebuild_nodes(&ui, &mut a);
                                } else {
                                    refresh_rows(&a);
                                }
                            }
                        }
                        Event::Analyzed { key, result, logs } => {
                            for l in logs {
                                push_log(&mut a, l);
                            }
                            if let Some(i) = a.projects.iter().position(|p| p.key == key) {
                                a.projects[i].loading = false;
                                let summary = match result {
                                    Ok(payload) => {
                                        let actual = payload.houdini.clone();
                                        // 自动模式以 hython 实际版本为准；用户手动指定过就保留选择
                                        if !a.projects[i].pinned {
                                            a.projects[i].houdini = actual.clone();
                                        }
                                        a.projects[i].global = payload.global;
                                        a.projects[i].nodes = payload.nodes;
                                        a.projects[i].error = None;
                                        let caches = a.projects[i]
                                            .nodes
                                            .iter()
                                            .filter(|n| n.cat() == Category::Cache)
                                            .count();
                                        let total = a.projects[i].nodes.len();
                                        let mut s = format!(
                                            "{}  解析完成：{} 个输出节点（缓存 {} / 渲染 {}）· Houdini {}",
                                            pyproc::now_hms(),
                                            total,
                                            caches,
                                            total - caches,
                                            a.projects[i].houdini
                                        );
                                        if a.projects[i].pinned
                                            && !actual.eq_ignore_ascii_case(&a.projects[i].houdini)
                                        {
                                            s.push_str(&format!("，hython 实际为 {actual}"));
                                        }
                                        s
                                    }
                                    Err(e) => {
                                        a.projects[i].error = Some(e.clone());
                                        format!("{}  解析失败：{}", pyproc::now_hms(), e)
                                    }
                                };
                                push_log(&mut a, summary);
                                let p = a.projects[i].clone();
                                let _ = a.ui_db.save_project(&p);
                            }
                            rebuild_shots(&ui, &mut a);
                            rebuild_nodes(&ui, &mut a);
                            if a.autorun && a.projects.iter().all(|p| !p.loading) {
                                a.autorun = false;
                                queue_everything(&mut a);
                                a.back.send(Cmd::Start);
                            }
                        }
                    }
                }
                if queue_changed || a.log_dirty {
                    flush_log(&ui, &mut a);
                }
            },
        );
    }

    // 调试用：--devices-open 启动即展开设备面板（配合 --snapshot 做界面回归）
    if std::env::args().any(|a| a == "--devices-open") {
        let ui_weak = ui.as_weak();
        let back = app.borrow().back.clone();
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_devices_open(true);
                let _ = back.send(Cmd::RefreshWorkers);
            }
        });
    }

    // 调试用：--pick-project <key 片段或 hip 路径片段> 先选中某个工程，
    // 给 `--click-node` 打靶用（回归时左栏常有好几个工程，默认选中的那个未必有节点）
    if let Some(pos) = std::env::args().position(|a| a == "--pick-project") {
        if let Some(pat) = std::env::args().nth(pos + 1) {
            let ui_weak = ui.as_weak();
            let app = app.clone();
            slint::Timer::single_shot(Duration::from_millis(1100), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let idx = app.borrow().projects.iter().position(|p| {
                        p.key.contains(&pat) || p.hip.to_string_lossy().contains(&pat)
                    });
                    if let Some(i) = idx {
                        ui.invoke_shot_selected(i as i32);
                    }
                }
            });
        }
    }

    // 调试用：--click-node <行号> 直接触发一次勾选回调，绕开鼠标命中测试
    if let Some(pos) = std::env::args().position(|a| a == "--click-node") {
        if let Some(i) = std::env::args()
            .nth(pos + 1)
            .and_then(|s| s.parse::<i32>().ok())
        {
            let ui_weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(1500), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.invoke_toggle_node(i);
                }
            });
        }
    }

    // 调试用：--debug-invoke clear-finished|restart-all 直接触发一次按钮回调，
    // 绕开鼠标命中测试，方便用快照做回归。
    // 多机那几个按钮还要带参数，写成 `worker-slots:<id>:<n>` / `worker-pause:<id>:<0|1>`
    if let Some(pos) = std::env::args().position(|a| a == "--debug-invoke") {
        if let Some(name) = std::env::args().nth(pos + 1) {
            // 默认 1.5 秒后触发；多机相关的要等 worker 连上来，用 --debug-invoke-delay 推后
            let delay = std::env::args()
                .position(|a| a == "--debug-invoke-delay")
                .and_then(|i| std::env::args().nth(i + 1))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(1500);
            let ui_weak = ui.as_weak();
            let app_dbg = app.clone();
            slint::Timer::single_shot(Duration::from_millis(delay), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut parts = name.split(':');
                    match parts.next().unwrap_or("") {
                        "clear-finished" => ui.invoke_clear_finished(),
                        "restart-all" => ui.invoke_restart_all(),
                        "start-all" => ui.invoke_start_all(),
                        "pause-all" => ui.invoke_pause_all(),
                        "cancel-all" => ui.invoke_cancel_all(),
                        "worker-slots" => {
                            let id = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                            let n = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(1);
                            ui.invoke_worker_slots(id, n);
                        }
                        "worker-pause" => {
                            let id = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                            let p = parts.next().map(|s| s == "1").unwrap_or(true);
                            ui.invoke_worker_pause(id, p);
                        }
                        "toggle-multi" => ui.invoke_toggle_multi(),
                        "toggle-devices" => ui.invoke_toggle_devices(),
                        // 退出确认回归：有任务在执行时弹浮层，快照能截到；
                        // 空闲时不弹（和真关窗一致），真关窗路径用 WM_CLOSE 验
                        "quit-confirm" => {
                            show_quit_confirm(&ui, &app_dbg.borrow());
                        }
                        // 界面回归用：把第 i 行直接标成「被拖动」，快照才能截到抬起样式
                        // （只改界面属性 drag-shot，不动工程顺序，所以截完就能退出）
                        "drag-lift" => {
                            let i = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                            ui.set_drag_shot(i);
                        }
                        // 左栏工程卡拖动回归：走真实链路摆出「拖到第 to 行、还没松手」
                        // 那一刻，用来截幽灵层 / 让位 / 空位（不用真鼠标）。
                        // 第三段是小数位移，用来截「卡片正好压在两张卡中间」那一帧
                        "shot-drag" => {
                            let from = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0).max(0);
                            let to = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                            let frac = parts.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
                            ui.invoke_shot_drag_start(from);
                            // 起点 y 由 begin_project_drag 从行数据里读，这里只需要喂位移
                            let step = ui.get_shot_row_h() + 2.0;
                            let dy = ((to - from) as f32 + frac) * step;
                            ui.invoke_shot_drag_move(from, dy, step);
                            eprintln!(
                                "shot-drag: row_h={} home_y={} dy={} gap_y={}",
                                ui.get_shot_row_h(),
                                ui.get_shot_drag_home_y(),
                                dy,
                                ui.get_shot_gap_y()
                            );
                        }
                        // 同上，但走完「松手」：验落位与落库
                        "shot-drop" => {
                            let from = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0).max(0);
                            let to = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                            let frac = parts.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
                            ui.invoke_shot_drag_start(from);
                            let step = ui.get_shot_row_h() + 2.0;
                            let dy = ((to - from) as f32 + frac) * step;
                            ui.invoke_shot_drag_move(from, dy, step);
                            ui.invoke_shot_drag_end();
                        }
                        // 本机加入/退出渲染队列。属性置灰时回调本身会挡掉，
                        // 所以这条只在「开了多机」的实例上有效果
                        "toggle-join-pool" => ui.invoke_toggle_join_pool(),
                        // 拖动回归：直接摆出「拖到第 to 行、还没松手」那一刻，
                        // 用来截幽灵层 / 让位 / 空位三件套（不用真的抓鼠标）
                        "drag-ghost" => {
                            let from = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0).max(0) as usize;
                            let to = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(1).max(0);
                            // 第三段是小数位移，用来截「卡片正好压在两张卡中间」那一帧
                            let frac = parts.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
                            debug_drag_to(&ui, from, to, frac, false);
                        }
                        // 同上，但走完整一次「按下 → 挪 → 松手」，用来验落位与重排
                        "drag-drop" => {
                            let from = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0).max(0) as usize;
                            let to = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(1).max(0);
                            let frac = parts.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
                            debug_drag_to(&ui, from, to, frac, true);
                        }
                        // 同上，但先打开「分组」开关：用来验标题行让位时跟不跟着卡走
                        "group-drag" => {
                            ui.invoke_toggle_queue_group();
                            let from = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0).max(0) as usize;
                            let to = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(1).max(0);
                            let frac = parts.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
                            debug_drag_to(&ui, from, to, frac, false);
                        }
                        other => eprintln!("未知的调试回调: {other}"),
                    }
                }
            });
        }
    }

    // 快照验收：--snapshot <bmp 路径>，--snapshot-delay <毫秒> 可推迟（自动化点击测试用）
    if let Some(pos) = std::env::args().position(|a| a == "--snapshot") {
        if let Some(path) = std::env::args().nth(pos + 1) {
            let delay = std::env::args()
                .position(|a| a == "--snapshot-delay")
                .and_then(|i| std::env::args().nth(i + 1))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(2600);
            let ui_weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(delay), move || {
                if let Some(ui) = ui_weak.upgrade() {
                    match ui.window().take_snapshot() {
                        Ok(buf) => {
                            let p = PathBuf::from(&path);
                            match snap::save_bmp(&p, buf.as_bytes(), buf.width(), buf.height()) {
                                Ok(()) => eprintln!("快照已保存: {}", p.display()),
                                Err(e) => eprintln!("快照写入失败: {e}"),
                            }
                        }
                        Err(e) => eprintln!("快照失败: {e}"),
                    }
                }
            });
        }
    }

    // 窗口尺寸：恢复上次关闭时的尺寸（首次运行 = 1600x820）
    restore_win_size(&ui, &app.borrow());

    // 点关闭按钮（X / Alt+F4）：
    //  - 有任务正在执行 → 弹确认框并保住窗口，真正退出交给 `on_quit_confirmed`
    //  - 没有任务在执行 → 不打扰，存好窗口尺寸直接关闭
    {
        let ui_weak = ui.as_weak();
        let app_close = app.clone();
        ui.window().on_close_requested(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return slint::CloseRequestResponse::HideWindow;
            };
            if show_quit_confirm(&ui, &app_close.borrow()) {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                save_win_size(&ui, &app_close.borrow());
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    {
        let app = app.clone();
        let ui_weak = ui.as_weak();
        ui.on_quit_confirmed(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            save_win_size(&ui, &app.borrow());
            let _ = ui.hide();
            let _ = slint::quit_event_loop();
        });
    }

    // 兜底自动保存：拖完窗口被强杀（或崩溃）也不会丢尺寸。
    // 1 秒一轮、值变了才写库，开销可以忽略
    let size_timer = slint::Timer::default();
    {
        let ui_weak = ui.as_weak();
        let app_size = app.clone();
        let mut last = (0u32, 0u32, false);
        size_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(1000),
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                let s = ui.window().size();
                let maxed = ui.window().is_maximized();
                if (s.width, s.height, maxed) != last {
                    last = (s.width, s.height, maxed);
                    save_win_size(&ui, &app_size.borrow());
                }
            },
        );
    }

    // 先建窗口，好让拖放接收器拿到 HWND
    ui.show()?;
    // 调试用：--probe-window 打印组件根元素的 layout-info。
    // 窗口「拖不动 / 没有最大化按钮」时先看这里：min == max 就说明根元素尺寸被写死了，
    // Slint 的 winit 后端会据此把窗口设成不可缩放（WS_THICKFRAME 都不会有）
    if std::env::args().any(|a| a == "--probe-window") {
        use slint::private_unstable_api::re_exports as re;
        let inner = re::WindowInner::from_pub(&ui.window());
        let comp = inner.component();
        let comp = re::vtable::VRc::borrow_pin(&comp);
        let h = comp.as_ref().layout_info(re::Orientation::Horizontal);
        let v = comp.as_ref().layout_info(re::Orientation::Vertical);
        eprintln!("H: {h:?}\nV: {v:?}\nsize={:?}", ui.window().size());
    }
    let code = ui.run();
    let _ = &timer;
    let _ = &size_timer;
    code
}

#[cfg(test)]
mod font_picker_tests {
    use super::*;

    fn fam(id: &str, label: &str) -> fonts::Family {
        fonts::Family {
            id: id.into(),
            label: label.into(),
        }
    }

    fn picker() -> FontPicker {
        FontPicker::new(vec![
            fam("", "系统默认"),
            fam("Microsoft YaHei", "微软雅黑"),
            fam("SimSun", "宋体"),
            fam("Noto Sans SC", "Noto Sans SC"),
        ])
    }

    /// 过滤同时认中文显示名和英文族名，英文不分大小写
    #[test]
    fn filter_matches_label_and_id() {
        let mut p = picker();
        p.filter = "宋".into();
        p.recompute();
        assert_eq!(p.shown, vec![2]);

        p.current = 3;
        p.filter = "noto".into();
        p.recompute();
        assert_eq!(p.shown, vec![3], "英文族名应该忽略大小写匹配");
        assert_eq!(p.cursor(), 0, "noto 只剩一项，当前字体正好是它");
        assert_eq!(p.current, 3, "过滤不该改掉已选字体");
    }

    /// 清空过滤词要能回到完整列表，且选中项回到原位
    #[test]
    fn clearing_filter_restores_selection() {
        let mut p = picker();
        p.current = 2;
        p.filter = "yahei".into();
        p.recompute();
        assert_eq!(p.cursor(), -1);
        p.filter = String::new();
        p.recompute();
        assert_eq!(p.shown.len(), 4);
        assert_eq!(p.cursor(), 2);
    }

    /// 匹配不到的过滤词给出空列表，而不是悄悄回到全量（否则用户以为过滤没生效）
    #[test]
    fn no_match_yields_empty_list() {
        let mut p = picker();
        p.filter = "zzz-no-such-font".into();
        p.recompute();
        assert!(p.shown.is_empty());
        assert_eq!(p.cursor(), -1);
    }
}

#[cfg(test)]
mod range_tests {
    use super::*;

    /// 用户从 1001-1050 改到 1001-1060，路上必经的中间态都必须「不算错」，
    /// 否则打字打到一半就被打断（就是踩过的坑）
    #[test]
    fn typing_intermediate_states_are_not_errors() {
        for s in [
            "1001-", "1001-1", "1001-10", "1001-106", "", "10", "1001",
            // 不连续帧输入过程中的中间态
            "1052,", "1052,1055,", "1052,1055,1065-", "1052,1055,1065-1070",
            "1052，", "1052;;",
        ] {
            assert!(!range_draft_bad(s), "「{s}」不该在打字时标红");
        }
    }

    /// 真不像帧范围的才立刻标红
    #[test]
    fn garbage_is_flagged_while_typing() {
        for s in [
            "1001-1a", "1.5", "abc", "1-2-3", "1001-1060帧", "1052,1065-1070-1080",
            "1052,abc",
        ] {
            assert!(range_draft_bad(s), "「{s}」应该标红");
        }
    }

    #[test]
    fn commit_parses_full_range() {
        assert_eq!(parse_frames("1001-1060").unwrap().label(), "1001-1060");
        assert_eq!(parse_frames(" 1001 - 1060 ").unwrap().label(), "1001-1060");
        assert_eq!(parse_frames("1001~1060").unwrap().label(), "1001-1060");
        assert_eq!(parse_frames("1001–1060").unwrap().label(), "1001-1060");
        assert_eq!(parse_frames("1050").unwrap().label(), "1050");
    }

    /// 核心需求：不连续的帧
    #[test]
    fn commit_parses_discrete_frames() {
        let f = parse_frames("1052,1055,1056,1065-1070").unwrap();
        assert_eq!(f.len(), 9);
        assert_eq!(f.label(), "1052,1055-1056,1065-1070");
        assert_eq!(
            f.expand(),
            vec![1052, 1055, 1056, 1065, 1066, 1067, 1068, 1069, 1070]
        );
    }

    /// 没打完才提交（用户输完就点了别处）要明确报错，而不是悄悄当成 1001-106
    #[test]
    fn commit_rejects_half_typed_and_reversed() {
        assert_eq!(parse_frames("1001-"), Err(FrameErr::Format));
        assert_eq!(parse_frames("1001-106"), Err(FrameErr::Reversed(1001, 106)));
        assert_eq!(parse_frames("1052,1070-1065"), Err(FrameErr::Reversed(1070, 1065)));
        assert_eq!(parse_frames(""), Err(FrameErr::Format));
        assert_eq!(parse_frames("-"), Err(FrameErr::Format));
        assert_eq!(parse_frames("1052,"), Ok(FrameSet::single(1052)));
    }
}

#[cfg(test)]
mod concurrency_tests {
    /// 取 `名字: [ ... ]` 方括号里的内容（第一次出现的位置就是声明处）
    fn array_after<'a>(src: &'a str, name: &str) -> &'a str {
        let at = src.find(name).unwrap_or_else(|| panic!("ui/app.slint 里找不到 {name}"));
        let rest = &src[at..];
        let lb = rest.find('[').expect("选项没写在方括号里");
        let rb = rest.find(']').expect("方括号没闭合");
        &rest[lb + 1..rb]
    }

    /// 并发下拉的文案和真实并发值必须一一对应。
    /// 文案是 1/2/3/4/6/8 这种不连续整数，一旦有人再拿「下标 + 1」当并发数，
    /// 就会出现选「6」实际跑 5 的错位——而编译期完全发现不了，只能靠这条守着。
    #[test]
    fn concurrency_labels_match_values() {
        let src = include_str!("../ui/app.slint");

        let labels: Vec<usize> = array_after(src, "concurrency-options")
            .split(',')
            .filter_map(|s| s.trim().trim_matches('"').parse().ok())
            .collect();
        let values: Vec<usize> = array_after(src, "concurrency-values")
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();

        assert!(!values.is_empty(), "没解析到 concurrency-values");
        assert_eq!(
            labels, values,
            "并发下拉的文案与真实值对不上，下拉下标不能直接当并发数用"
        );
    }
}

#[cfg(test)]
mod win_size_tests {
    use super::*;

    #[test]
    fn keeps_normal_size() {
        assert_eq!(clamp_win_size(1600.0, 820.0, 2560.0, 1408.0), (1600.0, 820.0));
    }

    #[test]
    fn clamps_tiny_size_up_to_minimum() {
        let (w, h) = clamp_win_size(200.0, 120.0, 2560.0, 1408.0);
        assert_eq!((w, h), MIN_WIN_SIZE);
    }

    #[test]
    fn clamps_huge_size_to_work_area() {
        // 上次在 4K 上关掉、这次 1080p 打开：不能开出比屏幕还大的窗口
        let (w, h) = clamp_win_size(3800.0, 2100.0, 1920.0, 1040.0);
        assert_eq!((w, h), (1920.0, 1040.0));
    }

    #[test]
    fn screen_smaller_than_minimum_does_not_invert() {
        // 极小屏（比如远程桌面）上工作区比最小尺寸还小，也不能让 clamp 反过来变成
        // 「下限 > 上限」而 panic
        let (w, h) = clamp_win_size(1600.0, 820.0, 800.0, 600.0);
        assert!(w >= 320.0 && h >= 240.0, "{w}x{h} 不该小于硬下限");
    }
}

#[cfg(test)]
mod project_order_tests {
    use super::*;

    fn proj(key: &str) -> Project {
        Project {
            key: key.into(),
            hip: PathBuf::from(format!("{key}.hip")),
            shot: key.into(),
            houdini: "20.5.684".into(),
            hython: PathBuf::from("hython.exe"),
            auto_version: None,
            pinned: false,
            nodes: Vec::new(),
            global: (1, 100),
            loading: false,
            error: None,
            hip_tone: 0,
        }
    }

    fn proj_tone(key: &str, tone: i32) -> Project {
        let mut p = proj(key);
        p.hip_tone = tone;
        p
    }

    #[test]
    fn loaded_projects_get_unique_hip_tones() {
        // 老库/新读进来的工程可能都带默认 0：统一分配后必须互不重复
        let mut projects = vec![proj("a"), proj("b"), proj("c")];
        ensure_unique_hip_tones(&mut projects);
        let tones: Vec<i32> = projects.iter().map(|p| p.hip_tone).collect();
        assert_eq!(tones, vec![0, 1, 2]);

        // 已经有唯一值时保持原样，不会因为重启整体换色
        let mut projects = vec![proj_tone("a", 3), proj_tone("b", 1)];
        ensure_unique_hip_tones(&mut projects);
        let tones: Vec<i32> = projects.iter().map(|p| p.hip_tone).collect();
        assert_eq!(tones, vec![3, 1]);
    }

    #[test]
    fn next_free_hip_tone_skips_taken_slots_and_reuses_freed() {
        let projects = vec![proj_tone("a", 0), proj_tone("b", 2)];
        assert_eq!(next_free_hip_tone(&projects), 1);
        // 删掉中间工程后空出来的槽可以给新工程
        let projects = vec![proj_tone("a", 0), proj_tone("c", 1)];
        assert_eq!(next_free_hip_tone(&projects), 2);
    }

    fn job_cat(id: &str, key: &str, cat: Category) -> JobSpec {
        let mut j = job(id, key);
        j.category = cat;
        j
    }

    fn keys_cats(jobs: &[JobSpec]) -> Vec<(&str, Category)> {
        jobs.iter()
            .map(|j| (j.project_key.as_str(), j.category))
            .collect()
    }

    #[test]
    fn new_job_joins_its_own_hip_group() {
        // 队列已经是 A 组 + B 组；A 的新节点必须插回 A 组末尾，而不是排到队尾
        let mut jobs = vec![
            job("a1", "a"),
            job("a2", "a"),
            job("b1", "b"),
            job("b2", "b"),
        ];
        let pos = grouped_insert_pos(&keys_cats(&jobs), "a", Category::Render);
        assert_eq!(pos, 2, "A 的新渲染节点应插到 A 组之后、B 组之前");
        jobs.insert(pos, job("a3", "a"));
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, vec!["a1", "a2", "a3", "b1", "b2"]);

        // 新工程没有对应分组时排到队尾，自成一组
        let pos = grouped_insert_pos(&keys_cats(&jobs), "c", Category::Render);
        assert_eq!(pos, jobs.len());
    }

    #[test]
    fn new_cache_stays_before_renders_inside_its_group() {
        // A 组：缓存、渲染；B 组：渲染。给 B 加缓存应插在 B 组渲染之前，而不是 A 组里
        let jobs = vec![
            job_cat("a1", "a", Category::Cache),
            job_cat("a2", "a", Category::Render),
            job_cat("b1", "b", Category::Render),
            job_cat("b2", "b", Category::Render),
        ];
        assert_eq!(
            grouped_insert_pos(&keys_cats(&jobs), "b", Category::Cache),
            2,
            "B 的新缓存要排在 B 组最前"
        );
        // 已有缓存时排在该组最后一个缓存之后
        let jobs = vec![
            job_cat("a1", "a", Category::Cache),
            job_cat("b1", "b", Category::Cache),
            job_cat("b2", "b", Category::Render),
        ];
        assert_eq!(
            grouped_insert_pos(&keys_cats(&jobs), "b", Category::Cache),
            2
        );
        // 给 A 追加渲染：仍在 A 组里（缓存之后、A 组末尾）
        let jobs = vec![
            job_cat("a1", "a", Category::Cache),
            job_cat("a2", "a", Category::Render),
            job_cat("b1", "b", Category::Render),
        ];
        assert_eq!(
            grouped_insert_pos(&keys_cats(&jobs), "a", Category::Render),
            2
        );
    }

    #[test]
    fn same_hip_split_into_two_runs_joins_the_last_group() {
        // 同工程被手动拖成两段：新节点并入最后一段，不在中间另起一组
        let jobs = vec![
            job("a1", "a"),
            job("b1", "b"),
            job("a2", "a"),
            job("c1", "c"),
        ];
        assert_eq!(
            grouped_insert_pos(&keys_cats(&jobs), "a", Category::Render),
            3,
            "应插在最后一段 A 之后、C 之前"
        );
    }

    fn job(id: &str, key: &str) -> JobSpec {
        JobSpec {
            id: id.into(),
            owner: String::new(),
            project_key: key.into(),
            hip: PathBuf::from("a.hip"),
            hython: PathBuf::from("hython.exe"),
            houdini: "20.5.684".into(),
            shot: key.into(),
            node_path: id.into(),
            node_type: String::new(),
            category: Category::Render,
            output: String::new(),
            frames: FrameSet::span(1, 10),
            sequential: false,
        }
    }

    #[test]
    fn saved_order_reorders_projects_and_appends_new_ones() {
        let order = vec!["c".to_string(), "a".to_string()];
        let mut projects = vec![proj("a"), proj("b"), proj("c")];
        sort_projects_by_order(&order, &mut projects);
        let keys: Vec<&str> = projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["c", "a", "b"], "没记过的 b 应排到末尾");
    }

    #[test]
    fn stale_keys_in_saved_order_are_ignored() {
        let order = vec!["gone".to_string(), "b".to_string()];
        let mut projects = vec![proj("a"), proj("b")];
        sort_projects_by_order(&order, &mut projects);
        let keys: Vec<&str> = projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["b", "a"]);
    }

    #[test]
    fn jobs_follow_project_order_but_keep_within_project_order() {
        let projects = vec![proj("b"), proj("a")];
        let mut jobs = vec![
            job("a1", "a"),
            job("b1", "b"),
            job("a2", "a"),
            job("b2", "b"),
        ];
        sort_jobs_by_project_order(&projects, &mut jobs);
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["b1", "b2", "a1", "a2"],
            "b 工程在前；同工程内保持提交先后"
        );
    }

    #[test]
    fn drag_moves_one_slot_per_row_height() {
        // 行高 50px：拖不到半行不动，跨过半行落一格，跨过一行半落两格
        assert_eq!(drag_target(2, (10.0f32 / 50.0).round() as i32, 5), 2);
        assert_eq!(drag_target(2, (-30.0f32 / 50.0).round() as i32, 5), 1);
        assert_eq!(drag_target(2, (-80.0f32 / 50.0).round() as i32, 5), 0);
        assert_eq!(drag_target(0, (140.0f32 / 50.0).round() as i32, 5), 3);
    }

    #[test]
    fn drag_target_is_clamped_to_both_ends() {
        // 一直往上拖 / 往下拖都不该越界，也不能因为负数转 usize 变成天文数字
        assert_eq!(drag_target(0, -5, 4), 0);
        assert_eq!(drag_target(3, 9, 4), 3);
        assert_eq!(drag_target(0, 0, 0), 0);
    }

    #[test]
    fn move_project_to_shifts_the_elements_in_between() {
        let mut projects = vec![proj("a"), proj("b"), proj("c"), proj("d")];
        // 把 a 拖到第 3 位：b/c 各上移一格，d 不动
        move_project_to(&mut projects, 0, 2);
        let keys: Vec<&str> = projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["b", "c", "a", "d"]);

        // 再拖回最前
        move_project_to(&mut projects, 2, 0);
        let keys: Vec<&str> = projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn move_project_to_ignores_out_of_range_and_noop() {
        let mut projects = vec![proj("a"), proj("b")];
        move_project_to(&mut projects, 0, 0);
        move_project_to(&mut projects, 5, 0);
        move_project_to(&mut projects, 0, 5);
        let keys: Vec<&str> = projects.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["a", "b"]);
    }

    #[test]
    fn move_item_to_puts_a_job_at_any_slot() {
        // 执行区拖动排序走的就是这条：把第 2 条挪到第 4 条的位置，中间的顺次前移
        let mut ids = vec!["a", "b", "c", "d"];
        move_item_to(&mut ids, 1, 3);
        assert_eq!(ids, vec!["a", "c", "d", "b"]);
        // 再拖回最前
        move_item_to(&mut ids, 3, 0);
        assert_eq!(ids, vec!["b", "a", "c", "d"]);
    }

    /// 一张卡 58px 高，五条：拖动落位按格算
    const STEP: f32 = 58.0;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn follow_offset_moves_the_next_row_one_to_one() {
        // 往下拖半行：紧邻的下方卡上移半行，再下面那张还不动
        assert!(approx(drag_follow_offset(2, 1, STEP * 0.5, STEP), -STEP * 0.5));
        assert_eq!(drag_follow_offset(3, 1, STEP * 0.5, STEP), 0.0);
        // 拖满一格：它正好补到原来的位置；下一张开始跟半格
        assert!(approx(drag_follow_offset(2, 1, STEP, STEP), -STEP));
        assert!(approx(drag_follow_offset(3, 1, STEP * 1.5, STEP), -STEP * 0.5));
        // 源头自己永远不动
        assert_eq!(drag_follow_offset(1, 1, STEP * 1.5, STEP), 0.0);
    }

    #[test]
    fn follow_offset_is_symmetric_when_dragging_up() {
        assert!(approx(drag_follow_offset(0, 1, -STEP * 0.5, STEP), STEP * 0.5));
        assert_eq!(drag_follow_offset(2, 1, -STEP * 0.5, STEP), 0.0);
        assert!(approx(drag_follow_offset(0, 1, -STEP, STEP), STEP));
        assert!(approx(drag_follow_offset(1, 2, -STEP * 1.5, STEP), STEP));
    }

    #[test]
    fn follow_offset_rejects_bad_measurements_and_respects_bounds() {
        let base = vec![0.0, 58.0, 116.0, 174.0];
        // 非法步长/位移时不让位，免得算出 NaN 把卡片扔出画布
        assert_eq!(drag_follow_offset(2, 1, 20.0, 0.0), 0.0);
        assert_eq!(drag_follow_offset(2, 1, f32::NAN, STEP), 0.0);
        // lo..hi 之外的行必须保持不动（分组时只在本组内让位）
        let ys = drag_follow_ys(&base, 1, STEP, STEP, 1, 2);
        assert_eq!(ys[0], 0.0);
        assert!(approx(ys[2], base[2] - STEP));
        assert_eq!(ys[3], base[3]);
    }

    #[test]
    fn drag_slot_keeps_the_slot_inside_the_dead_zone() {
        // 从第 2 行起拖，位移不到 0.62 格就不换位——这是防抖的核心：
        // 鼠标停在中线附近手抖 1~2px，落点不该来回跳
        for px in [-35.0, -20.0, -5.0, 0.0, 5.0, 20.0, 35.0] {
            assert_eq!(drag_slot(px, STEP, 2, 2, 5), 2, "位移 {px}px 不该换位");
        }
    }

    #[test]
    fn drag_slot_advances_once_past_the_hysteresis() {
        assert_eq!(drag_slot(37.0, STEP, 2, 2, 5), 3, "过 0.62 格要前进");
        assert_eq!(drag_slot(-37.0, STEP, 2, 2, 5), 1, "过 -0.62 格要后退");
        // 已经在第 3 行时，退回第 2 行同样要过 0.62 格，不然会贴着边界抖
        assert_eq!(drag_slot(30.0, STEP, 2, 3, 5), 3);
        assert_eq!(drag_slot(-30.0, STEP, 2, 3, 5), 2);
    }

    #[test]
    fn drag_slot_catches_up_when_flung_far() {
        // 一甩手跨多格：循环要一路收敛，不能一次只挪一行
        assert_eq!(drag_slot(58.0 * 3.0, STEP, 0, 0, 10), 3);
        assert_eq!(drag_slot(-58.0 * 4.0, STEP, 8, 8, 10), 4);
        // 越过两端就停在端点
        assert_eq!(drag_slot(58.0 * 40.0, STEP, 0, 0, 5), 4);
        assert_eq!(drag_slot(-58.0 * 40.0, STEP, 4, 4, 5), 0);
    }

    #[test]
    fn drag_slot_rejects_garbage_measurements() {
        // 行高没量出来（0 / NaN）时宁可不动，也不要算出个莫名其妙的落点
        assert_eq!(drag_slot(100.0, 0.0, 1, 1, 5), 1);
        assert_eq!(drag_slot(f32::NAN, STEP, 1, 1, 5), 1);
        assert_eq!(drag_slot(100.0, STEP, 0, 0, 0), 0);
    }

    #[test]
    fn clamp_to_group_keeps_jobs_inside_their_own_project() {
        // 两组：0-1 属于工程 a，2-4 属于工程 b
        let gids = vec![0, 0, 1, 1, 1];
        // 第 0 行往下一路拖，最多到第 1 行（不许插进 b 那段）
        assert_eq!(clamp_to_group(&gids, 0, 4), 1);
        // 第 3 行往上拖，最多到第 2 行
        assert_eq!(clamp_to_group(&gids, 3, 0), 2);
        // 组内怎么拖都不动
        assert_eq!(clamp_to_group(&gids, 4, 2), 2);
        // 空表 / 下标越界不 panic
        assert_eq!(clamp_to_group(&[], 0, 3), 3);
        assert_eq!(clamp_to_group(&gids, 99, 1), 1);
    }

    #[test]
    fn group_ids_marks_each_contiguous_run() {
        let ids = group_ids(&["a", "a", "b", "b", "c"]);
        assert_eq!(ids, vec![0, 0, 1, 1, 2]);
        // 同一个工程被拆成不连续的两段：仍然是两组（分组标题行也是这么画的）
        assert_eq!(group_ids(&["a", "b", "a"]), vec![0, 1, 2]);
        assert!(group_ids(&[]).is_empty());
    }
}

#[cfg(test)]
mod hip_tag_tests {
    use super::*;

    #[test]
    fn slot_is_stable_and_in_range() {
        let keys = [
            "devtest/sh010/sh010_efx.hip",
            "Y:\\2026\\ZhuiGuang\\b30\\b30365\\efx\\task\\houdini\\hip\\b30365.efx.water_mutual_fromLCA.v007.hip",
            "Y:\\2026\\ZhuiGuang\\b30\\b30365\\efx\\task\\houdini\\hip\\b30365.efx.sim_water.v012.hip",
        ];
        for k in keys {
            let s = hip_slot_hash(k);
            assert!((0..HIP_HASH_SLOTS as i32).contains(&s), "{k} 取到越界色槽 {s}");
            // 操作端兜底色槽要稳定：同一个 hip 每次都一样
            assert_eq!(s, hip_slot_hash(k), "同一个 hip 的色槽不稳定");
        }
    }

    #[test]
    fn palette_uses_unbounded_golden_angle_hues() {
        // app.slint 的 Hip.tone() 不再用固定几个分支的调色板：槽号经黄金角展开成
        // 色相，保证任意多个工程也不会撞色。改回有限分支会让不同工程出现同色。
        let src = include_str!("../ui/app.slint");
        let start = src.find("global Hip").expect("app.slint 里找不到 Hip 调色板");
        let rest = &src[start..];
        let end = rest.find("\n}\n").expect("Hip 调色板没有闭合");
        let body = &rest[..end];
        assert!(body.contains("hsv("), "Hip.tone 应该用 hsv 动态生成颜色");
        assert!(body.contains("137.508"), "Hip.tone 应该按黄金角展开色相");
        assert!(body.contains("mod("), "色相需要取模落在 0..360 度");
    }

    #[test]
    fn group_split_marks_only_adjacent_same_key() {
        let keys = ["a", "a", "b", "a", "c", "c", "c"];
        let got = group_split(&keys);
        assert_eq!(
            got,
            vec![
                (true, 2),
                (false, 0),
                (true, 1),
                // 被手动移开的同工程任务不再算一组：显示顺序就是执行顺序
                (true, 1),
                (true, 3),
                (false, 0),
                (false, 0),
            ]
        );
    }

    #[test]
    fn group_split_of_empty_queue_is_empty() {
        assert!(group_split(&[]).is_empty());
    }

    /// 行几何：分组标题的高度算在下一张卡头上，卡片之间留 5px
    #[test]
    fn queue_geom_stacks_headers_above_their_cards() {
        let (ys, total) = queue_geom(&[true, false, true], 50.0, true);
        assert_eq!(ys, vec![23.0, 78.0, 156.0]);
        // 最后一行往下再加一行高，末尾不留间隙
        assert_eq!(total, 206.0);
    }

    #[test]
    fn queue_geom_without_grouping_or_rows() {
        // 分组关掉时 group_first 一律不算钱，行与行只差行高 + 间隙
        let (ys, total) = queue_geom(&[true, true], 50.0, false);
        assert_eq!(ys, vec![0.0, 55.0]);
        assert_eq!(total, 105.0);
        // 空队列不能算出负数高度（界面按这个数给画布定高）
        let (ys, total) = queue_geom(&[], 50.0, true);
        assert!(ys.is_empty());
        assert_eq!(total, 0.0);
    }

    /// 工程列表没有分组标题，行与行只差「行高 + 2px 间隙」
    #[test]
    fn shot_geom_stacks_rows_without_headers() {
        let (ys, total) = shot_geom(3, 54.0);
        assert_eq!(ys, vec![0.0, 56.0, 112.0]);
        // 末行往下只加一行高，末尾不留间隙
        assert_eq!(total, 166.0);
        let (ys, total) = shot_geom(0, 54.0);
        assert!(ys.is_empty());
        assert_eq!(total, 0.0);
    }

    /// 工程卡三行文字：小字号不许把卡压扁，大字号要跟着长高（否则正文被裁）
    #[test]
    fn shot_row_h_holds_three_text_lines() {
        assert_eq!(shot_row_h(1.0), 54.0);
        assert!((shot_row_h(1.45) - 74.7).abs() < 0.01);
        // 再小的字号也不低于底线
        assert_eq!(shot_row_h(0.5), SHOT_H_MIN);
    }

    /// 行高下限 50：小字号不许把卡片压扁，大字号按倍率长高
    #[test]
    fn queue_row_h_follows_font_scale_with_a_floor() {
        assert_eq!(queue_row_h(1.0), 50.0);
        // 默认 1.15 档 51.75px：和改版前卡片实际高度几乎一致
        assert!((queue_row_h(1.15) - 51.75).abs() < 0.01);
        assert!((queue_row_h(1.45) - 65.25).abs() < 0.01);
    }

    #[test]
    fn hip_label_comes_from_job_id_key() {
        let id = "Y:\\x\\b30365.efx.sim_water.v012.hip::/out/mantra1@WORKSTATION";
        assert_eq!(hip_label_of(id, "hip"), "b30365.efx.sim_water.v012");
        // 取不到 key 时退回 shot，不能显示空标题
        assert_eq!(hip_label_of("::/out/mantra1@WS", "sh010"), "sh010");
    }

    /// 状态栏只换显示符号：反斜杠一律变成正斜杠，别把已有的正斜杠弄坏
    #[test]
    fn display_path_uses_forward_slashes() {
        let win = std::path::Path::new(r"Y:\2026\ZhuiGuang\b30\task\a.hip");
        assert_eq!(display_path(win), "Y:/2026/ZhuiGuang/b30/task/a.hip");
        let uni = std::path::Path::new(r"\\server\share\shot\a.hip");
        assert_eq!(display_path(uni), "//server/share/shot/a.hip");
        let rel = std::path::Path::new("devtest/sh010/sh010_efx.hip");
        assert_eq!(display_path(rel), "devtest/sh010/sh010_efx.hip");
    }
}

#[cfg(test)]
mod quit_confirm_tests {
    use super::*;

    #[test]
    fn no_confirm_when_nothing_is_running() {
        // 空闲和「只有排队、没有执行中」都不该拦退出
        assert!(quit_hint_text(0, 0).is_none());
        assert!(quit_hint_text(0, 5).is_none());
    }

    #[test]
    fn hint_mentions_running_and_queued_counts() {
        let h = quit_hint_text(2, 0).expect("有任务执行时必须弹确认");
        assert!(h.contains("2 个任务正在执行"), "{h}");
        assert!(!h.contains("排队"), "{h}");

        let h = quit_hint_text(3, 4).expect("有任务执行时必须弹确认");
        assert!(h.contains("3 个任务正在执行") && h.contains("4 个排队"), "{h}");
    }
}
