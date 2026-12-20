use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::frames::FrameSet;

// ───────────────────────── 分类 ─────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Category {
    #[default]
    Cache,
    Render,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Cache => "缓存",
            Category::Render => "渲染",
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Cache => "cache",
            Category::Render => "render",
        }
    }
    pub fn parse(s: &str) -> Category {
        if s.eq_ignore_ascii_case("render") {
            Category::Render
        } else {
            Category::Cache
        }
    }
}

// ───────────────────────── 任务状态 ─────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum JobStatus {
    #[default]
    Queued,
    Running,
    Success,
    Failed,
    Skipped,
    Canceled,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Queued => "排队",
            JobStatus::Running => "执行中",
            JobStatus::Success => "成功",
            JobStatus::Failed => "失败",
            JobStatus::Skipped => "跳过",
            JobStatus::Canceled => "取消",
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Success => "success",
            JobStatus::Failed => "failed",
            JobStatus::Skipped => "skipped",
            JobStatus::Canceled => "canceled",
        }
    }
    /// 同时认库里的英文键（queued/success…）和界面快照里的中文标签（排队/成功…）：
    /// 快照里 status 存的是 label()，只按英文匹配会一律落到 Queued
    pub fn parse(s: &str) -> JobStatus {
        match s {
            "running" | "执行中" => JobStatus::Running,
            "success" | "成功" => JobStatus::Success,
            "failed" | "失败" => JobStatus::Failed,
            "skipped" | "跳过" => JobStatus::Skipped,
            "canceled" | "取消" => JobStatus::Canceled,
            _ => JobStatus::Queued,
        }
    }
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            JobStatus::Success | JobStatus::Failed | JobStatus::Skipped | JobStatus::Canceled
        )
    }
    /// 界面上状态徽标的色调：0 灰 / 1 蓝 / 2 绿 / 3 红 / 4 琥珀
    pub fn tone(self) -> i32 {
        match self {
            JobStatus::Queued => 0,
            JobStatus::Running => 1,
            JobStatus::Success => 2,
            JobStatus::Failed => 3,
            JobStatus::Skipped => 4,
            JobStatus::Canceled => 0,
        }
    }
}

// ───────────────────────── 解析结果 ─────────────────────────

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NodeInfo {
    pub path: String,
    #[serde(rename = "type", default)]
    pub ntype: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub output_parm: Option<String>,
    #[serde(default)]
    pub fstart: Option<i32>,
    #[serde(default)]
    pub fend: Option<i32>,
}

impl NodeInfo {
    pub fn cat(&self) -> Category {
        Category::parse(&self.category)
    }
}

/// 节点表的规范顺序：缓存（0）在前、渲染（1）在后，同类按路径**自然序**
/// （`cache_2` 排在 `cache_10` 前，不是字典序的 0,1,10,2）。
///
/// 解析结果和从库里读回来的旧工程都走这里：老库里的 nodes_json 是当年按字典序
/// 排好存进去的，只在解析时排会让已有工程一直是乱序。
pub fn sort_nodes(nodes: &mut [NodeInfo]) {
    nodes.sort_by(|a, b| {
        let ra = if a.cat() == Category::Cache { 0u8 } else { 1u8 };
        let rb = if b.cat() == Category::Cache { 0u8 } else { 1u8 };
        ra.cmp(&rb)
            .then_with(|| crate::natsort::cmp(&a.path, &b.path))
    });
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct GlobalRange {
    #[serde(default)]
    pub fstart: Option<i32>,
    #[serde(default)]
    pub fend: Option<i32>,
    #[serde(default)]
    pub rfstart: Option<i32>,
    #[serde(default)]
    pub rfend: Option<i32>,
}

impl GlobalRange {
    /// 默认帧范围：$RFSTART~$RFEND 优先，回退 $FSTART~$FEND
    pub fn default_range(&self) -> (i32, i32) {
        let a = self.rfstart.or(self.fstart).unwrap_or(1);
        let b = self.rfend.or(self.fend).unwrap_or(100);
        if b < a {
            (a, a)
        } else {
            (a, b)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct AnalyzeFile {
    #[serde(default)]
    pub hip: Option<String>,
    #[serde(default)]
    pub houdini: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub traceback: Option<String>,
    #[serde(default)]
    pub global: GlobalRange,
    #[serde(default)]
    pub nodes: Vec<NodeInfo>,
}

// ───────────────────────── 工程 ─────────────────────────

#[derive(Clone, Debug)]
pub struct Project {
    pub key: String,
    pub hip: PathBuf,
    pub shot: String,
    pub houdini: String,
    pub hython: PathBuf,
    /// hip 里记录的 Houdini 制作版本（读不到就是 None）
    pub auto_version: Option<String>,
    /// 用户手动指定过版本（此时不再跟随自动识别 / 默认版本）
    pub pinned: bool,
    pub nodes: Vec<NodeInfo>,
    pub global: (i32, i32),
    pub loading: bool,
    pub error: Option<String>,
    /// hip 身份色槽：同一工程的方块 / 队列色条 / 分组标题共用，互不重复。
    /// 存在工程身上而不是按下标算：拖动工程排序时颜色跟着走，不会整体换色。
    pub hip_tone: i32,
}

impl Project {
    pub fn file_name(&self) -> String {
        self.hip
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

// ───────────────────────── 队列任务 ─────────────────────────

/// Rust 侧的任务定义（引擎的真实输入）
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub id: String,
    /// 谁提交的（主机名）。空串 = 本机提交（单机模式，或调度中心自己在界面上加的）。
    ///
    /// 多操作端模式下客户端只能取消/移除 owner 是自己的任务，所以这个字段
    /// 不能缺——缺了 B 机就能删掉 A 机的活。见 `docs/multi-client.md`。
    pub owner: String,
    pub project_key: String,
    pub hip: PathBuf,
    pub hython: PathBuf,
    pub houdini: String,
    pub shot: String,
    pub node_path: String,
    pub node_type: String,
    pub category: Category,
    pub output: String,
    /// 本任务要跑的帧集合：连续区间与不连续帧都行（1052,1055,1065-1070）
    pub frames: FrameSet,
    /// 顺序执行：整包交给一台机器，绝不切片。
    ///
    /// 输出路径带 `$F` 只说明「每帧写不同文件」，不代表「帧与帧无关」。
    /// 解算类节点（SOP solver / 依赖上一帧的 cache）分片后结果会错，而且错得
    /// 很隐蔽——程序判断不出来，只能由人勾。默认关（允许分片）。
    pub sequential: bool,
}

impl JobSpec {
    pub fn title(&self) -> String {
        self.node_path
            .rsplit('/')
            .next()
            .unwrap_or(&self.node_path)
            .to_string()
    }
}

/// 新任务在队列里的落点：同工程已有任务时归入它所在的分组（同一 hip 保持连续），
/// 组内仍遵守「缓存排在渲染之前」；队列里还没有这个工程就排到队尾。
///
/// `items` 是队列当前的 (project_key, category) 序列。若同工程被手动拖成不连续的
/// 多段，就并入最后一段（最近那个分组）。
pub fn grouped_insert_pos(
    items: &[(&str, Category)],
    key: &str,
    cat: Category,
) -> usize {
    let Some(last) = items.iter().rposition(|(k, _)| *k == key) else {
        return items.len();
    };
    let mut start = last;
    while start > 0 && items[start - 1].0 == key {
        start -= 1;
    }
    if cat == Category::Cache {
        (start..=last)
            .rfind(|&i| items[i].1 == Category::Cache)
            .map(|i| i + 1)
            .unwrap_or(start)
    } else {
        last + 1
    }
}

/// 引擎推给界面的任务快照
///
/// 也要序列化：多操作端模式下它同时是「调度中心推给客户端的队列快照」，
/// 客户端收到后原样喂进自己的 `Event::Queue`，界面代码不用知道数据从哪来。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct JobView {
    pub id: String,
    pub key: String,
    pub node_path: String,
    pub title: String,
    pub shot: String,
    pub category: String,
    pub range: String,
    pub status: String,
    pub progress: i32,
    pub frames: String,
    pub tone: i32,
    pub message: String,
    /// 正在/曾经跑这个任务的机器（"本机"、worker 主机名，逗号分隔）。
    /// 只有在有人接手后才有值，排队中是空串。
    pub host: String,
    /// 顺序执行标记（界面上是「顺序 / 并行」切换）
    pub sequential: bool,
    /// 提交者主机名。客户端据此判断「这条任务我能不能取消」。
    /// 老数据没有这个字段，serde 默认成空串（视为调度中心自己的，客户端一律不许动）
    #[serde(default)]
    pub owner: String,
    /// 帧集合的**规范写法**（`1052,1055-1056`）。
    ///
    /// `range` 是给人看的显示串（长了会截断），操作端要拿这一份回填自己的
    /// 「帧范围」输入框，否则看到的范围和实际跑的范围会是两回事。
    #[serde(default)]
    pub spec_frames: String,
}

// ───────────────────────── 事件 ─────────────────────────

pub struct AnalyzePayload {
    pub houdini: String,
    pub global: (i32, i32),
    pub nodes: Vec<NodeInfo>,
}

pub enum Event {
    Queue(Vec<JobView>),
    Log(String),
    /// 设备面板：在线 worker 的快照
    Workers(Vec<crate::remote::WorkerView>),
    /// 操作端与调度中心的连接状态（只在客户端模式下出现）。
    /// `why` 非空时说明断在什么上（连接被拒 / 口令不对 / 对端没开多机）
    Link {
        connected: bool,
        peer: String,
        why: String,
    },
    Analyzed {
        key: String,
        result: Result<AnalyzePayload, String>,
        logs: Vec<String>,
    },
}

