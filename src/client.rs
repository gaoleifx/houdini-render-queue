//! 操作端（多机客户端）：把界面接到别处的调度中心上。
//!
//! 设计见 `docs/multi-client.md`。这里只做两件事：
//!
//! 1. **上行**：把界面的意图（提交 / 取消 / 移除 / 改帧 / 上下移 / 开始暂停）
//!    翻成 `Msg` 发出去。断线期间压进缓冲，重连后补发——否则用户点完取消
//!    正好赶上网络抖一下，那个请求就凭空消失了。
//! 2. **下行**：把 `Snapshot` 原样喂成 `Event::Queue` / `Event::Workers`。
//!    界面那边根本不区分「数据来自本地引擎还是网络」，`rebuild_queue()` 一行都不用改。
//!
//! 队列的唯一写者是调度中心的引擎。操作端连数据库都不打开调度中心那份，
//! 所有写操作都是「请求」，被拒（越权 / 文件不可见）时靠 `Ack` 回话。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::model::{Event, JobSpec};
use crate::remote::{JobSpecDto, Msg, PROTO};

/// 断线期间攒着的请求上限。攒太多说明对端已经不在了，再多也没意义。
const PENDING_MAX: usize = 200;

/// 重连退避上限。调度中心重启一般十几秒，5 秒足够跟回来。
const BACKOFF_MAX: u64 = 5;

pub struct Client {
    addr: String,
    host: String,
    /// 写通道。断线时是 None，请求落到 `pending`。
    out: Mutex<Option<Sender<String>>>,
    pending: Mutex<Vec<String>>,
    seq: AtomicU64,
    /// 最近快照里「本机提交的」任务 id，取消全部时用。
    mine: Mutex<Vec<String>>,
    connected: AtomicBool,
}

impl Client {
    /// 起链路。立刻返回，连接与重连都在后台线程里跑。
    pub fn start(addr: String, token: String, host: String, evt: Sender<Event>) -> Arc<Client> {
        let c = Arc::new(Client {
            addr: addr.clone(),
            host,
            out: Mutex::new(None),
            pending: Mutex::new(Vec::new()),
            seq: AtomicU64::new(1),
            mine: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
        });
        let bg = c.clone();
        thread::spawn(move || bg.run(token, evt));
        c
    }

    pub fn peer(&self) -> &str {
        &self.addr
    }

    pub fn me(&self) -> &str {
        &self.host
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// 本机提交、还在队列里的任务 id（快照里 owner 是本机的那些）。
    pub fn my_jobs(&self) -> Vec<String> {
        self.mine.lock().unwrap().clone()
    }

    // ───────────────────────── 上行 ─────────────────────────

    pub fn submit(&self, specs: &[JobSpec]) {
        if specs.is_empty() {
            return;
        }
        let seq = self.next_seq();
        let jobs: Vec<JobSpecDto> = specs.iter().map(JobSpecDto::of).collect();
        self.send(Msg::SubmitJobs { seq, jobs });
    }

    pub fn cancel(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let seq = self.next_seq();
        self.send(Msg::CancelJobs { seq, ids });
    }

    pub fn remove(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let seq = self.next_seq();
        self.send(Msg::RemoveJobs { seq, ids });
    }

    /// 取消本机提交的全部任务。别人的不动——这是操作端和调度中心最大的区别。
    pub fn cancel_all_mine(&self) {
        let ids = self.my_jobs();
        if ids.is_empty() {
            return;
        }
        self.cancel(ids);
    }

    pub fn set_frames(&self, id: String, frames: String) {
        let seq = self.next_seq();
        self.send(Msg::SetFrames { seq, id, frames });
    }

    pub fn move_job(&self, id: String, delta: i32) {
        let seq = self.next_seq();
        self.send(Msg::MoveJob { seq, id, delta });
    }

    pub fn set_sequential(&self, id: String, sequential: bool) {
        let seq = self.next_seq();
        self.send(Msg::SetSequential {
            seq,
            id,
            sequential,
        });
    }

    /// `start` / `pause` / `restart`
    pub fn queue_ctrl(&self, action: &str) {
        let seq = self.next_seq();
        self.send(Msg::QueueCtrl {
            seq,
            action: action.to_string(),
        });
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst)
    }

    fn send(&self, m: Msg) {
        let line = m.to_line();
        let mut out = self.out.lock().unwrap();
        if let Some(tx) = out.as_ref() {
            if tx.send(line.clone()).is_ok() {
                return;
            }
            // 写线程已经走了：转缓冲，等重连补发
            *out = None;
        }
        drop(out);
        let mut p = self.pending.lock().unwrap();
        if p.len() < PENDING_MAX {
            p.push(line);
        }
    }

    /// 连上了：接管写通道，把断线期间攒的请求按原顺序补发。
    fn bind(&self, tx: Sender<String>) {
        let mut out = self.out.lock().unwrap();
        *out = Some(tx.clone());
        drop(out);
        let mut p = self.pending.lock().unwrap();
        for line in p.drain(..) {
            if tx.send(line).is_err() {
                break;
            }
        }
    }

    fn unbind(&self) {
        self.connected.store(false, Ordering::SeqCst);
        *self.out.lock().unwrap() = None;
    }

    // ───────────────────────── 后台链路 ─────────────────────────

    fn run(&self, token: String, evt: Sender<Event>) {
        let mut backoff = 1u64;
        loop {
            let began = std::time::Instant::now();
            let why = match self.session(&token, &evt) {
                Ok(()) => "连接已断开".to_string(),
                Err(e) => e,
            };
            self.unbind();
            let _ = evt.send(Event::Link {
                connected: false,
                peer: self.addr.clone(),
                why: why.clone(),
            });
            let _ = evt.send(Event::Log(format!(
                "{}  与调度中心 {} 的连接断了：{}（{backoff} 秒后重连）",
                crate::pyproc::now_hms(),
                self.addr,
                why
            )));
            thread::sleep(Duration::from_secs(backoff));
            // 撑过 10 秒的连接说明配置是对的，下次断线从头退避，别一上来就等 5 秒
            backoff = if began.elapsed() > Duration::from_secs(10) {
                1
            } else {
                (backoff * 2).min(BACKOFF_MAX)
            };
        }
    }

    fn session(&self, token: &str, evt: &Sender<Event>) -> Result<(), String> {
        let stream = TcpStream::connect(&self.addr)
            .map_err(|e| format!("连不上（{}）", friendly(&e)))?;
        let _ = stream.set_nodelay(true);
        // 握手最多等 30 秒：连上了却不说话（不是调度中心的端口）要能自己退出来，
        // 否则界面会永远停在「连接中」
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let read_half = stream
            .try_clone()
            .map_err(|e| format!("取句柄失败：{e}"))?;
        let mut write_half = stream;

        let (otx, orx) = mpsc::channel::<String>();
        // 写线程自己不退出：它靠 channel 关闭收工。Client::unbind 丢掉写通道时它就结束了
        thread::spawn(move || {
            for line in orx {
                if writeln!(write_half, "{line}").is_err() || write_half.flush().is_err() {
                    break;
                }
            }
        });

        self.bind(otx);
        // 报到。slots=0、houdini 空：操作端不执行任何东西，报这些只会误导调度中心。
        self.send(Msg::Hello {
            seq: 0,
            ver: PROTO,
            host: self.host.clone(),
            slots: 0,
            houdini: Vec::new(),
            token: token.to_string(),
            resume: Vec::new(),
            role: crate::remote::Role::Client,
        });

        let mut reader = BufReader::new(read_half);
        let mut buf = String::new();
        let mut welcomed = false;
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => return Err("调度中心关掉了连接".into()),
                Ok(_) => {}
                Err(e) => return Err(format!("读失败：{e}")),
            }
            let line = buf.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Msg>(line) else {
                continue;
            };
            match msg {
                Msg::ClientWelcome {
                    master,
                    proto,
                    jobs,
                    workers,
                    running,
                    ..
                } => {
                    if proto != PROTO {
                        // 服务端已经挡了，这里是双保险：真出现说明被老版本接了
                        return Err(format!("对端协议 {proto} ≠ {PROTO}，两端 exe 要同版本"));
                    }
                    self.connected.store(true, Ordering::SeqCst);
                    welcomed = true;
                    // 握手完就不再限时：队列可能几小时没变化，读阻塞是正常的
                    let _ = reader.get_ref().set_read_timeout(None);
                    let _ = evt.send(Event::Link {
                        connected: true,
                        peer: format!("{}（{master}）", self.addr),
                        why: String::new(),
                    });
                    let _ = evt.send(Event::Log(format!(
                        "{}  已连接到调度中心 {master}，队列 {} 个任务{}",
                        crate::pyproc::now_hms(),
                        jobs.len(),
                        if running { "（正在跑）" } else { "" }
                    )));
                    self.publish(jobs, workers, evt);
                }
                Msg::Snapshot { jobs, workers, .. } => {
                    self.publish(jobs, workers, evt);
                }
                Msg::Ack { ok, why, .. } => {
                    if !ok && !why.is_empty() {
                        let _ = evt.send(Event::Log(format!(
                            "{}  服务器拒绝了这次操作：{why}",
                            crate::pyproc::now_hms()
                        )));
                    }
                }
                Msg::Denied { why, .. } => {
                    // 口令不对 / 版本不对：重连也没用，但用户可能正在改配置，
                    // 所以不退进程，只把话讲清楚，让退避循环继续试
                    return Err(why);
                }
                _ => {}
            }
            if !welcomed {
                // 头一条不是 ClientWelcome：这个端口不是调度中心（或版本太老）
                return Err("对端没有回 ClientWelcome（这个端口是多机主控吗？）".into());
            }
        }
    }

    /// 把一份快照翻译成界面认识的事件，并记下哪些任务是自己提交的。
    fn publish(&self, jobs: Vec<crate::model::JobView>, workers: Vec<crate::remote::WorkerView>, evt: &Sender<Event>) {
        {
            let mut mine = self.mine.lock().unwrap();
            mine.clear();
            mine.extend(
                jobs.iter()
                    .filter(|j| !j.owner.is_empty() && j.owner == self.host)
                    .map(|j| j.id.clone()),
            );
        }
        let _ = evt.send(Event::Queue(jobs));
        if !workers.is_empty() {
            let _ = evt.send(Event::Workers(workers));
        }
    }
}

/// 把 `io::Error` 翻成用户能看懂的话：连不上比「os error 10061」有用得多。
fn friendly(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => "对方没开多机，或端口不对".into(),
        std::io::ErrorKind::TimedOut => "连接超时（防火墙 / IP 写错？）".into(),
        std::io::ErrorKind::WouldBlock => "连接超时（防火墙 / IP 写错？）".into(),
        _ => e.to_string(),
    }
}
