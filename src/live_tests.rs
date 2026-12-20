//! 真进程联调（E2E）。
//!
//! 这些用例起**真的 worker 子进程**（同一个 exe 加 `--worker`），走完
//! 握手 → 派块 → 跑 hython → 回报 → 落盘 的全链路，而不是在测试里假装一个 worker。
//!
//! 环境依赖：`devtest/inst/22.0.429/bin/hython.bat`（假 hython，不用装 Houdini）。
//! 缺 exe 或缺假 hython 时直接跳过，别在别人的机器上红一片。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::remote::{AssignReq, DoneKind, Hub, HubEvent, LocalWorker, Msg, WorkerView, PROTO};

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn worker_exe() -> Option<PathBuf> {
    // 测试二进制在 target/debug/deps/ 下，worker 是 target/debug/houdini-render-queue.exe
    let cur = std::env::current_exe().ok()?;
    let debug = cur.parent()?.parent()?;
    let exe = debug.join("houdini-render-queue.exe");
    exe.exists().then_some(exe)
}

fn fake_hython() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("devtest/inst/22.0.429/bin/hython.bat");
    p.exists().then_some(p)
}

/// 让假 hython 写极小文件（模拟空缓存）的包装脚本。
/// 只改子进程环境，不污染并行跑着的其他用例。
fn empty_cache_hython() -> Option<PathBuf> {
    let hy = fake_hython()?;
    let dir = std::env::temp_dir().join("hrq-live").join("empty-hython");
    std::fs::create_dir_all(&dir).ok()?;
    let bat = dir.join("hython_empty.bat");
    let body = format!(
        "@echo off\r\nset \"HRQ_FAKE_EMPTY=1\"\r\nset \"HRQ_FAKE_FRAME_SEC=0.01\"\r\ncall \"{}\" %*\r\n",
        hy.display()
    );
    std::fs::write(&bat, body).ok()?;
    Some(bat)
}

/// 让假 hython 完全不写盘（模拟这次渲染静默没落盘）的包装脚本。
fn untouched_cache_hython() -> Option<PathBuf> {
    let hy = fake_hython()?;
    let dir = std::env::temp_dir().join("hrq-live").join("untouched-hython");
    std::fs::create_dir_all(&dir).ok()?;
    let bat = dir.join("hython_untouched.bat");
    // HRQ_OUTPUT_WAIT_SEC=0：失败场景不用等写盘轮询，测试跑得快
    let body = format!(
        "@echo off\r\nset \"HRQ_FAKE_NOFILE=1\"\r\nset \"HRQ_FAKE_FRAME_SEC=0.01\"\r\nset \"HRQ_OUTPUT_WAIT_SEC=0\"\r\ncall \"{}\" %*\r\n",
        hy.display()
    );
    std::fs::write(&bat, body).ok()?;
    Some(bat)
}

/// 按分片内容决定成败的假 hython 包装脚本：块内帧号全都 <= low_max 时
/// 写空缓存（HRQ_FAKE_EMPTY=1），其余块正常写。用来构造「一个分片空缓存
/// 失败、另一个分片正常成功」的场景。
fn split_empty_hython(tag: &str, low_max: i32) -> Option<PathBuf> {
    fake_hython()?;
    let dir = std::env::temp_dir().join("hrq-live").join(tag);
    std::fs::create_dir_all(&dir).ok()?;
    let devtest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("devtest");
    let py = dir.join("split_wrapper.py");
    let script = r#"
import json, os, subprocess, sys
args = sys.argv[1:]
plan = args[args.index("--plan") + 1]
with open(plan, encoding="utf-8") as fh:
    frames = json.load(fh).get("frames", [])
low = int(os.environ.get("HRQ_SPLIT_LOW", "0"))
env = os.environ.copy()
if frames and max(frames) <= low:
    env["HRQ_FAKE_EMPTY"] = "1"
    env["HRQ_FAKE_FRAME_SEC"] = "0.01"
else:
    env["HRQ_FAKE_FRAME_SEC"] = "0.05"
sys.exit(subprocess.call([sys.executable] + args, env=env))
"#;
    std::fs::write(&py, script.trim_start()).ok()?;
    let bat = dir.join("hython_split.bat");
    let body = format!(
        "@echo off\r\nset \"PYTHONPATH={}\"\r\nset \"HRQ_SPLIT_LOW={}\"\r\npython \"{}\" %*\r\n",
        devtest.display(),
        low_max,
        py.display()
    );
    std::fs::write(&bat, body).ok()?;
    Some(bat)
}

/// 丢掉 ##DONE 行的假 hython 包装脚本（模拟 ##FINISH 到了却漏帧回报）。
fn drop_done_hython() -> Option<PathBuf> {
    fake_hython()?;
    let dir = std::env::temp_dir().join("hrq-live").join("drop-done");
    std::fs::create_dir_all(&dir).ok()?;
    let devtest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("devtest");
    let py = dir.join("drop_wrapper.py");
    let script = r#"
import subprocess, sys
p = subprocess.Popen(
    [sys.executable] + sys.argv[1:],
    stdout=subprocess.PIPE, text=True, encoding="utf-8",
    errors="replace", bufsize=1,
)
for line in p.stdout:
    if line.startswith('##DONE'):
        continue
    sys.stdout.write(line)
    sys.stdout.flush()
sys.exit(p.wait())
"#;
    std::fs::write(&py, script.trim_start()).ok()?;
    let bat = dir.join("hython_drop_done.bat");
    let body = format!(
        "@echo off\r\nset \"PYTHONPATH={}\"\r\nset \"HRQ_FAKE_FRAME_SEC=0.01\"\r\npython \"{}\" %*\r\n",
        devtest.display(),
        py.display()
    );
    std::fs::write(&bat, body).ok()?;
    Some(bat)
}

/// 假 hou 的 $HIP 固定为 devtest/out，缓存输出落在 devtest/out/geo/cache.####.bgeo.sc
fn cache_out_path(frame: i32) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("devtest/out/geo")
        .join(format!("cache.{frame:04}.bgeo.sc"))
}

/// 预置一份「上一次渲染留下的」旧缓存（2048 字节，与假渲染新产物同大小）
fn seed_old_cache(frame: i32) {
    let p = cache_out_path(frame);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, b"old!".repeat(512)).unwrap();
}

fn spawn_worker(
    exe: &Path,
    hy: &Path,
    port: u16,
    token: &str,
    slots: u32,
    frame_sec: &str,
) -> Proc {
    let child = Command::new(exe)
        .arg("--worker")
        .arg("--connect")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--token")
        .arg(token)
        .arg("--slots")
        .arg(slots.to_string())
        .env("HRQ_HYTHON", hy)
        .env("HRQ_FAKE_FRAME_SEC", frame_sec)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("起不来 worker 子进程");
    Proc(child)
}

/// 带自定义主机名的 worker（同机多 worker 回归用，避免主机名相同被当成同一台）
fn spawn_named_worker(
    exe: &Path,
    hy: &Path,
    port: u16,
    token: &str,
    slots: u32,
    frame_sec: &str,
    host: &str,
) -> Proc {
    let child = Command::new(exe)
        .arg("--worker")
        .arg("--connect")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--token")
        .arg(token)
        .arg("--slots")
        .arg(slots.to_string())
        .arg("--host")
        .arg(host)
        .env("HRQ_HYTHON", hy)
        .env("HRQ_FAKE_FRAME_SEC", frame_sec)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("起不来 worker 子进程");
    Proc(child)
}

fn wait_online(rx: &Receiver<HubEvent>, wait: Duration) -> Option<WorkerView> {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Ok(HubEvent::Online(v)) = rx.recv_timeout(Duration::from_millis(200)) {
            return Some(v);
        }
    }
    None
}

/// 假 hip：render.py 里 `hou.hipFile.load` 是空实现，有这个文件就够
fn fake_hip(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("hrq-live").join(tag);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("sh010.hip");
    std::fs::write(&p, b"# fake hip for live test\n").unwrap();
    p
}

fn block_name(frames: &[i32]) -> String {
    match (frames.first(), frames.last()) {
        (Some(a), Some(b)) if a == b => format!("{a}"),
        (Some(a), Some(b)) => format!("{a}-{b}"),
        _ => "-".into(),
    }
}

fn req(job: &str, chunk: &str, hip: &Path, frames: Vec<i32>) -> AssignReq {
    AssignReq {
        job: job.into(),
        chunk: chunk.into(),
        hip: hip.to_string_lossy().to_string(),
        node: "/out/geo_cache".into(),
        houdini: "22.0.429".into(),
        output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
        frames,
        exclude: Vec::new(),
    }
}

/// 跑到收到一块的结束回报为止：返回（帧回报, 结束类型, 明细）
fn collect(rx: &Receiver<HubEvent>, wait: Duration) -> (Vec<i32>, Option<(DoneKind, String)>) {
    let mut frames = Vec::new();
    let mut done = None;
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && done.is_none() {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(HubEvent::Frame { frame, .. }) => frames.push(frame),
            Ok(HubEvent::Done { kind, detail, .. }) => done = Some((kind, detail)),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    (frames, done)
}

/// 全链路：握手 → 派一块 → 逐帧回报 → 结束 → 输出文件真的落盘。
#[test]
fn live_chunk_end_to_end() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        eprintln!("缺 worker exe 或假 hython，跳过");
        return;
    };
    let port = 17911;
    let Ok((hub, rx)) = Hub::start(port, "TK1") else {
        eprintln!("端口 {port} 被占用，跳过");
        return;
    };
    let _w = spawn_worker(&exe, &hy, port, "TK1", 1, "0.02");
    let v = wait_online(&rx, Duration::from_secs(30)).expect("worker 没上线");
    assert_eq!(v.slots, 1);
    assert!(v.online && !v.paused);
    assert!(v.houdini.contains("22.0.429"), "版本上报不对：{}", v.houdini);

    let hip = fake_hip("e2e");
    let frames: Vec<i32> = (9401..=9405).collect();
    let t = hub
        .dispatch(&req("k::5400", "9401-9405", &hip, frames.clone()))
        .expect("没有可用 worker");
    assert_eq!(t.host, v.host);

    let (mut got, done) = collect(&rx, Duration::from_secs(90));
    got.sort();
    assert_eq!(got, frames, "帧回报不全（少了就是进度账丢了）");
    let (kind, detail) = done.expect("没收到结束回报");
    assert_eq!(kind, DoneKind::Ok, "{detail}");

    // 假 hython 的 $HIP 指向 devtest/out，输出应该逐帧落盘
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("devtest/out/geo");
    for f in &frames {
        let p = out.join(format!("cache.{f:04}.bgeo.sc"));
        assert!(p.exists(), "输出没写出来：{}", p.display());
    }

    // 这一块跑完后槽位必须还回来，否则设备面板会永远少一台机器的产能
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && hub.idle_slots() != 1 {
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(hub.idle_slots(), 1, "结束后槽位没还回来");
}

/// 工程不可见 → worker 当场 reject，主控把帧退回队列，且**不能**算成执行失败
/// （不然几台机器都缺路径就把任务判死了，本机连试都没试过）。
#[test]
fn live_reject_missing_hip() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17912;
    let Ok((hub, rx)) = Hub::start(port, "") else {
        return;
    };
    let _w = spawn_worker(&exe, &hy, port, "", 1, "0.02");
    assert!(
        wait_online(&rx, Duration::from_secs(30)).is_some(),
        "worker 没上线"
    );

    let hip = std::env::temp_dir().join("hrq-live/nope/nope.hip");
    let _ = std::fs::remove_file(&hip);
    assert!(hub.dispatch(&req("k::5401", "1-3", &hip, vec![1, 2, 3])).is_some());

    let (frames, done) = collect(&rx, Duration::from_secs(30));
    assert!(frames.is_empty(), "拒单的块不该报帧：{frames:?}");
    let (kind, detail) = done.expect("没收到结束回报");
    assert_eq!(kind, DoneKind::Reject, "拒单被当成 {kind:?} 了：{detail}");
    assert!(
        detail.contains("工程不可见") || detail.contains("拒绝"),
        "{detail}"
    );

    // 同一个块不会再派回同一台（Hub 记了 rejected）
    let req2 = req("k::5401", "1-3", &hip, vec![1, 2, 3]);
    assert!(hub.dispatch(&req2).is_none(), "被拒的块又派回同一台了");
}

/// 2 槽机器同时跑两块，取消**先派出去**的那块，另一块不受影响。
/// 以前 master 只看「最后一次派发的块」、worker 只有一个全局取消标记，
/// 这个场景一条取消消息都发不出去。
#[test]
fn live_cancel_first_of_two_chunks() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17913;
    let Ok((hub, rx)) = Hub::start(port, "") else {
        return;
    };
    let _w = spawn_worker(&exe, &hy, port, "", 1, "0.2");
    let v = wait_online(&rx, Duration::from_secs(30)).expect("worker 没上线");

    // 界面把槽位改成 2：顺带验一下 Msg::Slots 真生效（否则第二块派不出去）
    hub.set_slots(v.id, 2);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && hub.idle_slots() != 2 {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(hub.idle_slots(), 2, "调槽位没生效");

    let hip = fake_hip("cancel");
    let a: Vec<i32> = (9501..=9516).collect();
    let b: Vec<i32> = (9521..=9524).collect();
    let ca = block_name(&a);
    let cb = block_name(&b);
    assert!(
        hub.dispatch(&req("k::5410", &ca, &hip, a.clone())).is_some(),
        "第一块派不出去"
    );
    assert!(
        hub.dispatch(&req("k::5410", &cb, &hip, b.clone())).is_some(),
        "第二块派不出去（槽位没算对）"
    );

    thread::sleep(Duration::from_millis(900));
    hub.cancel("k::5410", &ca);

    let deadline = Instant::now() + Duration::from_secs(40);
    let mut res: std::collections::HashMap<String, DoneKind> = Default::default();
    let mut counts: std::collections::HashMap<String, usize> = Default::default();
    while Instant::now() < deadline && res.len() < 2 {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(HubEvent::Frame { chunk, .. }) => *counts.entry(chunk).or_default() += 1,
            Ok(HubEvent::Done { chunk, kind, .. }) => {
                res.insert(chunk, kind);
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert_eq!(
        res.get(&ca),
        Some(&DoneKind::Canceled),
        "先派出去的那块没被取消：{res:?}"
    );
    assert!(
        counts.get(&ca).copied().unwrap_or(0) < a.len(),
        "取消生效得太晚（整块已经跑完），用例失去意义"
    );
    assert_eq!(
        res.get(&cb),
        Some(&DoneKind::Ok),
        "取消 A 把 B 也带停了：{res:?}"
    );
    assert_eq!(counts.get(&cb).copied().unwrap_or(0), b.len());
}

/// 口令不对：worker 收到 Denied 立刻退出（不无限重连），主控也不收它。
#[test]
fn live_wrong_token_exits() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17914;
    let Ok((hub, _rx)) = Hub::start(port, "RIGHT") else {
        return;
    };
    let mut w = spawn_worker(&exe, &hy, port, "WRONG", 1, "0.02");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut code = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = w.0.try_wait() {
            code = st.code();
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(code, Some(3), "口令不对的 worker 没有按约定退出（3）");
    assert_eq!(hub.online_count(), 0);
}

/// 主控没了再回来：worker 应该带着 resume 重连，新主控接管在跑的块。
/// 断线期间渲完的帧靠 Link 缓冲补发——少了这一环，那些帧会被重跑并覆盖输出。
#[test]
fn live_resume_after_master_restart() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17915;
    let hip = fake_hip("resume");
    // 帧数故意给足：要保证「重连那一刻这块还在跑」。机器忙的时候 python 起得慢，
    // 12 帧 0.3s 的块可能在重连之前就跑完了，用例会变成测「空 resume」。
    let frames: Vec<i32> = (9601..=9640).collect();
    let chunk = block_name(&frames);

    // 第一个主控：手写一个只会握手 + 派活的最小服务端。
    // 先占住端口，worker 一上来就能连；接上以后立刻把监听关掉（等价于主控进程没了）。
    let l = TcpListener::bind(("127.0.0.1", port)).expect("17915 被占用，跳过");
    let _w = spawn_worker(&exe, &hy, port, "", 1, "0.3");
    let (s, _) = l.accept().expect("worker 没连上来");
    drop(l);

    let (gone_tx, gone_rx) = std::sync::mpsc::channel::<()>();
    {
        let hip = hip.to_string_lossy().to_string();
        let frames = frames.clone();
        let chunk = chunk.clone();
        thread::spawn(move || {
            let _ = s.set_nodelay(true);
            let mut wr = s.try_clone().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let _ = rd.read_line(&mut line); // Hello
            let welcome = Msg::Welcome {
                seq: 0,
                master: "FAKE".into(),
                proto: PROTO,
                poll_ms: 100,
                resumed: 0,
            };
            let _ = writeln!(wr, "{}", welcome.to_line());
            let assign = Msg::Assign {
                seq: 1,
                job: "k::5420".into(),
                chunk,
                hip,
                node: "/out/geo_cache".into(),
                houdini: "22.0.429".into(),
                output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
                frames,
            };
            let _ = writeln!(wr, "{}", assign.to_line());
            let _ = wr.flush();
            // 等到两帧渲完再「进程消失」
            let mut dones = 0;
            while dones < 2 {
                line.clear();
                match rd.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.contains("##DONE") {
                            dones += 1;
                        }
                    }
                }
            }
            drop(s); // 连接关掉
            let _ = gone_tx.send(());
        });
    }
    let _ = gone_rx.recv_timeout(Duration::from_secs(60));

    let mut hub2 = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok((h, rx)) = Hub::start(port, "") {
            hub2 = Some((h, rx));
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
    let (hub2, rx2) = hub2.expect("旧连接没放开，端口起不来");

    let deadline = Instant::now() + Duration::from_secs(40);
    let mut online = None;
    let mut resumed: Option<Vec<i32>> = None;
    while Instant::now() < deadline && (online.is_none() || resumed.is_none()) {
        match rx2.recv_timeout(Duration::from_millis(200)) {
            Ok(HubEvent::Online(v)) => online = Some(v),
            Ok(HubEvent::Resumed { frames, .. }) => resumed = Some(frames),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    let online = online.expect("worker 没重连回来");
    assert!(online.online);
    assert_eq!(online.busy, 1, "接管来的块没算成忙，会再压一块上去");
    assert_eq!(
        resumed.map(|f| f.len()),
        Some(frames.len()),
        "resume 没报全帧，那些帧会被重跑"
    );
    assert_eq!(hub2.idle_slots(), 0, "接管期间不该有空闲槽");
}

// ===================== 引擎级：本机 + worker 一起跑 =====================
//
// 上面几个用例只验 Hub 与 worker 这条链。真正决定「多机是不是好用」的是引擎：
// 帧怎么切、切给谁、本地和远端会不会抢同一帧、跑完账对不对。这里把整个
// 引擎（queue::Engine）连同真 worker 子进程一起跑起来。

use crate::db::Db;
use crate::frames::FrameSet;
use crate::model::{Category, Event, JobSpec, JobStatus, JobView};
use crate::queue::{Cmd, Engine};

fn job(id: &str, hip: &Path, hy: &Path, frames: FrameSet) -> JobSpec {
    JobSpec {
        id: id.into(),
        owner: String::new(),
        project_key: "k".into(),
        hip: hip.to_path_buf(),
        hython: hy.to_path_buf(),
        houdini: "22.0.429".into(),
        shot: "sh010".into(),
        node_path: "/out/geo_cache".into(),
        node_type: "rop_geometry".into(),
        category: Category::Cache,
        output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
        frames,
        sequential: false,
    }
}

/// 起一套「主控引擎 + 一个真 worker」，返回引擎、事件口和一个杀进程的把手。
fn rig(tag: &str, port: u16, exe: &Path, hy: &Path) -> (Engine, Receiver<Event>, Arc<Hub>, Proc) {
    let dir = std::env::temp_dir().join("hrq-live").join(tag).join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let (hub, hrx) = Hub::start(port, "").expect("起不来 Hub");
    eng.send(Cmd::AttachHub(hub.clone(), hrx));
    let w = spawn_worker(exe, hy, port, "", 1, "0.08");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && hub.online_count() == 0 {
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(hub.online_count(), 1, "worker 没上线");
    (eng, erx, hub, w)
}

/// 排空事件直到队列里出现指定状态；返回最后一次快照和这段时间的日志。
fn pump_until(
    erx: &Receiver<Event>,
    want: JobStatus,
    wait: Duration,
) -> (Vec<JobView>, Vec<String>) {
    let deadline = Instant::now() + wait;
    let mut logs = Vec::new();
    let mut last: Vec<JobView> = Vec::new();
    while Instant::now() < deadline {
        match erx.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Queue(v)) => {
                let hit = v.iter().any(|j| j.status == want.label());
                last = v;
                if hit {
                    return (last, logs);
                }
            }
            Ok(Event::Log(l)) => logs.push(l),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    (last, logs)
}

/// 40 帧的可分片任务 + 一个 worker：引擎应该切一半给远端、留一部分在本机，
/// 两边都真的出力（卡片标签变成「多机 2」），最后 40 帧一帧不少。
#[test]
fn live_engine_splits_between_local_and_worker() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let hip = fake_hip("engine");
    let (eng, erx, _hub, _w) = rig("engine", 17921, &exe, &hy);
    let frames = FrameSet::parse("9701-9740").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::5500", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Success, Duration::from_secs(180));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Success.label(),
        "日志：\n{}",
        logs.join("\n")
    );
    assert_eq!(j.progress, 100);
    assert_eq!(j.frames, "40 / 40 帧");
    assert_eq!(
        j.host, "多机 2",
        "只有一台出过力（标签 {}），切分没生效",
        j.host
    );

    let text = logs.join("\n");
    assert!(text.contains("派给"), "没有派给远端的记录：\n{text}");
    assert!(text.contains("开始："), "本机没跑起来：\n{text}");

    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("devtest/out/geo");
    for f in 9701..=9740 {
        let p = out.join(format!("cache.{f:04}.bgeo.sc"));
        assert!(p.exists(), "第 {f} 帧没有输出：{}", p.display());
    }
    eng.send(Cmd::Shutdown);
}

/// 取消：本机线程和远端块都要停。
/// 以前写成 if r.running {…} else if !r.blocks.is_empty() {…}，只取消本地那半，
/// worker 会把自己那半渲到底——用户点了取消，机器还在跑。
#[test]
fn live_engine_cancel_stops_local_and_remote() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let hip = fake_hip("engine-cancel");
    let (eng, erx, _hub, _w) = rig("engine-cancel", 17922, &exe, &hy);
    let frames = FrameSet::parse("9801-9840").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::5510", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    // 等到「既派给了远端、本机也开始跑」再取消
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut text = String::new();
    let mut last: Vec<JobView> = Vec::new();
    while Instant::now() < deadline {
        match erx.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Queue(v)) => last = v,
            Ok(Event::Log(l)) => {
                text.push_str(&l);
                text.push('\n');
            }
            Ok(_) => {}
            Err(_) => {}
        }
        if text.contains("派给") && text.contains("开始：") {
            break;
        }
    }
    assert!(text.contains("派给"), "没派给远端：\n{text}");
    assert!(text.contains("开始："), "本机没跑起来：\n{text}");
    let before = last.first().map(|j| j.progress).unwrap_or(0);

    eng.send(Cmd::CancelAll);

    // 采样 4 秒：取消之后进度应该基本不动（只有正在跑的那一帧会落地）
    let sample_deadline = Instant::now() + Duration::from_secs(4);
    let mut after = before;
    while Instant::now() < sample_deadline {
        match erx.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Queue(v)) => {
                if let Some(j) = v.first() {
                    after = j.progress;
                }
                last = v;
            }
            Ok(Event::Log(l)) => {
                text.push_str(&l);
                text.push('\n');
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    // 40 帧的 12% ≈ 5 帧：远端那半不停的话会再涨 40 以上
    assert!(
        after - before <= 12,
        "取消后进度还在猛涨（{before}% → {after}%），远端那一半没停：\n{text}"
    );

    // 终态可能在上面的采样窗口里已经到了，没有新事件就别干等 20 秒
    if last.first().map(|j| j.status.as_str()) != Some(JobStatus::Canceled.label()) {
        let (v, _) = pump_until(&erx, JobStatus::Canceled, Duration::from_secs(20));
        if !v.is_empty() {
            last = v;
        }
    }
    let views = last;
    let st = views.first().map(|j| j.status.clone()).unwrap_or_default();
    let dump: Vec<String> = views
        .iter()
        .map(|j| format!("{}={} {}", j.id, j.status, j.frames))
        .collect();
    assert_eq!(
        st,
        JobStatus::Canceled.label(),
        "最终状态不是取消：{st}（{} 张卡：{dump:?}）\n{text}",
        views.len()
    );
    eng.send(Cmd::Shutdown);
}

/// 关掉多机（UI 上那个开关）之后，worker 必须停手。
/// 以前 stop() 只清空池子、不断连接：worker 手上的块会继续渲到结束，
/// 而主控已经把那些帧退回本地队列——同一帧被两个进程写一遍。
#[test]
fn live_stop_multimachine_stops_worker() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17916;
    let Ok((hub, rx)) = Hub::start(port, "") else {
        return;
    };
    let _w = spawn_worker(&exe, &hy, port, "", 1, "0.15");
    assert!(wait_online(&rx, Duration::from_secs(30)).is_some(), "worker 没上线");

    let hip = fake_hip("stop");
    let frames: Vec<i32> = (9901..=9940).collect();
    assert!(hub
        .dispatch(&req("k::5430", &block_name(&frames), &hip, frames.clone()))
        .is_some());

    // 等它真开始写盘，再关多机
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("devtest/out/geo");
    let count = |frames: &[i32]| {
        frames
            .iter()
            .filter(|f| out.join(format!("cache.{f:04}.bgeo.sc")).exists())
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && count(&frames) < 2 {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(count(&frames) >= 2, "worker 没跑起来");

    hub.stop();
    thread::sleep(Duration::from_millis(700));
    let settled = count(&frames);
    thread::sleep(Duration::from_secs(3));
    let later = count(&frames);
    assert!(
        later - settled <= 2,
        "关掉多机后 worker 还在渲（{settled} → {later} 帧），会和本地重跑抢同一批文件"
    );
}

/// 同一台机器重连：设备面板不能一行行地攒「离线」条目。
#[test]
fn live_reconnect_does_not_duplicate_rows() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17917;
    let Ok((hub, rx)) = Hub::start(port, "") else {
        return;
    };
    let w = spawn_worker(&exe, &hy, port, "", 1, "0.02");
    assert!(wait_online(&rx, Duration::from_secs(30)).is_some(), "worker 没上线");
    assert_eq!(hub.views().len(), 1);

    // 杀掉 worker 再起一个同名进程（同 COMPUTERNAME）：应当合并成一行
    drop(w);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && hub.online_count() != 0 {
        thread::sleep(Duration::from_millis(100));
    }
    let _w2 = spawn_worker(&exe, &hy, port, "", 1, "0.02");
    assert!(wait_online(&rx, Duration::from_secs(30)).is_some(), "worker 没重连");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        hub.views().len(),
        1,
        "重连后设备面板多出一行：{:?}",
        hub.views().iter().map(|v| (v.id, v.host.clone(), v.online)).collect::<Vec<_>>()
    );
}


// ───────────────────── 操作端：多客户端提交到同一条队列 ─────────────────────
//
// 这些用例连的是真 Hub（同一个 TCP 端口），用一个最小的「操作端」实现走完
// 握手 → 收快照 → 提交 / 取消 → 收 Ack。业务逻辑全在服务端，客户端一侧
// 只是收发 JSON，所以不需要起界面进程。

use crate::remote::{JobSpecDto, Role};
use std::io::Read;
use std::net::TcpStream;

/// 最小操作端：手写行协议，自己维护行缓冲。
///
/// 不用 `BufReader::read_line` 是因为它带读超时会把半行读丢——这里用裸 read
/// 加自己的缓冲区，超时只是「这一轮没消息」，不会破坏流的完整性。
struct Client {
    s: TcpStream,
    buf: String,
    seq: u64,
}

impl Client {
    fn connect(port: u16, host: &str, token: &str) -> Client {
        let s = TcpStream::connect(("127.0.0.1", port)).expect("连不上 Hub");
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(Duration::from_millis(150)));
        let mut c = Client {
            s,
            buf: String::new(),
            seq: 0,
        };
        let seq = c.next_seq();
        c.send(&Msg::Hello {
            seq,
            ver: PROTO,
            host: host.into(),
            slots: 0,
            houdini: vec!["22.0.429".into()],
            token: token.into(),
            resume: Vec::new(),
            role: Role::Client,
        });
        c
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn send(&mut self, m: &Msg) {
        let _ = writeln!(self.s, "{}", m.to_line());
        let _ = self.s.flush();
    }

    /// 等一条满足条件的消息。中间的 `Snapshot` 推送直接跳过。
    fn wait<T>(&mut self, mut f: impl FnMut(&Msg) -> Option<T>, wait: Duration) -> Option<T> {
        let deadline = Instant::now() + wait;
        let mut chunk = [0u8; 8192];
        loop {
            while let Some(pos) = self.buf.find('\n') {
                let line: String = self.buf.drain(..=pos).collect();
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(m) = serde_json::from_str::<Msg>(line) {
                    if let Some(v) = f(&m) {
                        return Some(v);
                    }
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            match self.s.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => self.buf.push_str(&String::from_utf8_lossy(&chunk[..n])),
                Err(_) => {}
            }
        }
    }

    fn welcome(&mut self, wait: Duration) -> Vec<crate::model::JobView> {
        self.wait(
            |m| match m {
                Msg::ClientWelcome { jobs, .. } => Some(jobs.clone()),
                _ => None,
            },
            wait,
        )
        .expect("没收到 ClientWelcome")
    }

    fn ack(&mut self, seq: u64, wait: Duration) -> (bool, String) {
        self.wait(
            |m| match m {
                Msg::Ack { seq: s, ok, why } if *s == seq => Some((*ok, why.clone())),
                _ => None,
            },
            wait,
        )
        .expect("没收到 Ack")
    }

    fn submit(&mut self, jobs: Vec<JobSpecDto>) -> (bool, String) {
        let seq = self.next_seq();
        self.send(&Msg::SubmitJobs { seq, jobs });
        self.ack(seq, Duration::from_secs(10))
    }

    fn cancel(&mut self, ids: Vec<String>) -> (bool, String) {
        let seq = self.next_seq();
        self.send(&Msg::CancelJobs { seq, ids });
        self.ack(seq, Duration::from_secs(10))
    }

    fn remove(&mut self, ids: Vec<String>) -> (bool, String) {
        let seq = self.next_seq();
        self.send(&Msg::RemoveJobs { seq, ids });
        self.ack(seq, Duration::from_secs(10))
    }
}

fn dto(id: &str, owner: &str, hip: &Path, hy: &Path, frames: &str) -> JobSpecDto {
    JobSpecDto {
        id: id.into(),
        owner: owner.into(),
        project_key: "k".into(),
        hip: hip.to_string_lossy().to_string(),
        hython: hy.to_string_lossy().to_string(),
        houdini: "22.0.429".into(),
        shot: "sh010".into(),
        node_path: "/out/geo_cache".into(),
        node_type: "rop_geometry".into(),
        category: "cache".into(),
        output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
        frames: frames.into(),
        sequential: false,
    }
}

/// 排空引擎事件，顺便把队列快照转给 Hub 缓存——真实程序里这一步是主界面
/// 的事件循环做的（收到 `Event::Queue` 后调 `hub.push_snapshot`）。
fn pump_to_snap(
    erx: &Receiver<Event>,
    hub: &Arc<Hub>,
    want: usize,
    wait: Duration,
) -> Vec<crate::model::JobView> {
    let deadline = Instant::now() + wait;
    let mut last = Vec::new();
    while Instant::now() < deadline {
        match erx.recv_timeout(Duration::from_millis(150)) {
            Ok(Event::Queue(v)) => {
                hub.push_snapshot(&v, false);
                last = v;
                if last.len() >= want {
                    return last;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    hub.push_snapshot(&last, false);
    last
}

fn ids_of(views: &[crate::model::JobView]) -> Vec<String> {
    views.iter().map(|v| v.id.clone()).collect()
}

/// 接入就能看到队列，且队列顺序与库里一致。
#[test]
fn live_client_welcomes_with_queue() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17931;
    let hip = fake_hip("client-welcome");
    let (eng, erx, hub, _w) = rig("client-welcome", port, &exe, &hy);

    eng.send(Cmd::SetJobs(vec![
        job("k::6001@PC-A", &hip, &hy, FrameSet::parse("1-4").unwrap()),
        job("k::6002@PC-A", &hip, &hy, FrameSet::parse("1-4").unwrap()),
    ]));
    let views = pump_to_snap(&erx, &hub, 2, Duration::from_secs(15));
    assert_eq!(views.len(), 2, "引擎没把队列推出来");

    let mut c = Client::connect(port, "PC-B", "");
    let got = c.welcome(Duration::from_secs(10));
    assert_eq!(got.len(), 2, "Welcome 里的队列条数不对：{got:?}");
    assert_eq!(ids_of(&got), ids_of(&views), "顺序和服务端不一致");
    eng.send(Cmd::Shutdown);
}

/// 两台机器先后提交：队列顺序 = 提交顺序，owner 各是各的。
#[test]
fn live_client_submit_keeps_order() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17932;
    let hip = fake_hip("client-order");
    let (eng, erx, hub, _w) = rig("client-order", port, &exe, &hy);
    pump_to_snap(&erx, &hub, 0, Duration::from_millis(400));

    let mut a = Client::connect(port, "PC-A", "");
    a.welcome(Duration::from_secs(10));
    let mut b = Client::connect(port, "PC-B", "");
    b.welcome(Duration::from_secs(10));

    let sa = a.submit(vec![
        dto("k::6101@PC-A", "PC-A", &hip, &hy, "1-4"),
        dto("k::6102@PC-A", "PC-A", &hip, &hy, "1-4"),
        dto("k::6103@PC-A", "PC-A", &hip, &hy, "1-4"),
    ]);
    assert!(sa.0, "A 提交失败：{}", sa.1);
    let sb = b.submit(vec![
        dto("k::6104@PC-B", "PC-B", &hip, &hy, "1-4"),
        dto("k::6105@PC-B", "PC-B", &hip, &hy, "1-4"),
    ]);
    assert!(sb.0, "B 提交失败：{}", sb.1);

    let views = pump_to_snap(&erx, &hub, 5, Duration::from_secs(20));
    let want = vec![
        "k::6101@PC-A",
        "k::6102@PC-A",
        "k::6103@PC-A",
        "k::6104@PC-B",
        "k::6105@PC-B",
    ];
    assert_eq!(
        ids_of(&views),
        want.to_vec(),
        "队列顺序不是提交顺序：{:?}",
        ids_of(&views)
    );
    // owner 由服务端盖的是「连接报的主机名」，不是客户端自报的字段
    assert_eq!(views[0].owner, "PC-A");
    assert_eq!(views[4].owner, "PC-B");

    eng.send(Cmd::Shutdown);
}

/// 别人的任务取消不掉——这是权限的核心，漏了 B 机就能删 A 机半夜的活。
#[test]
fn live_client_cannot_touch_others_jobs() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17933;
    let hip = fake_hip("client-auth");
    let (eng, erx, hub, _w) = rig("client-auth", port, &exe, &hy);
    pump_to_snap(&erx, &hub, 0, Duration::from_millis(400));

    let mut a = Client::connect(port, "PC-A", "");
    a.welcome(Duration::from_secs(10));
    let mut b = Client::connect(port, "PC-B", "");
    b.welcome(Duration::from_secs(10));

    let (ok, why) = a.submit(vec![dto("k::6201@PC-A", "PC-A", &hip, &hy, "1-4")]);
    assert!(ok, "A 提交失败：{why}");
    let views = pump_to_snap(&erx, &hub, 1, Duration::from_secs(15));
    assert_eq!(views.len(), 1);

    // B 试图取消 A 的任务
    let (ok, why) = b.cancel(vec!["k::6201@PC-A".into()]);
    assert!(!ok, "B 竟然能取消 A 的任务");
    assert!(why.contains("别的机器") || why.contains("不是"), "拒绝理由不对：{why}");

    // B 试图移除也不行
    let (ok, _) = b.remove(vec!["k::6201@PC-A".into()]);
    assert!(!ok, "B 竟然能移除 A 的任务");

    // 任务还在，状态没被改动。
    // 这里不能等「下一条队列快照」：被拒的取消/移除本来就不改队列，引擎没有
    // 新事件可推；并行跑测试时偶尔一条都等不到，pump_to_snap 会返回空列表。
    // 拿提交后那份快照当基线，期间真要是来了空队列快照也算抓现行。
    let mut views = views;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match erx.recv_timeout(Duration::from_millis(150)) {
            Ok(Event::Queue(v)) => {
                hub.push_snapshot(&v, false);
                views = v;
                if views.is_empty() {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert_eq!(views.len(), 1, "任务被 B 弄没了：{:?}", ids_of(&views));
    assert_ne!(views[0].status, JobStatus::Canceled.label());

    eng.send(Cmd::Shutdown);
}

/// 自己的任务可以取消、也可以移除；移除后队列里就没有了。
#[test]
fn live_client_can_cancel_and_remove_own() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let port = 17934;
    let hip = fake_hip("client-own");
    let (eng, erx, hub, _w) = rig("client-own", port, &exe, &hy);
    pump_to_snap(&erx, &hub, 0, Duration::from_millis(400));

    let mut a = Client::connect(port, "PC-A", "");
    a.welcome(Duration::from_secs(10));

    let (ok, why) = a.submit(vec![
        dto("k::6301@PC-A", "PC-A", &hip, &hy, "1-4"),
        dto("k::6302@PC-A", "PC-A", &hip, &hy, "1-4"),
    ]);
    assert!(ok, "提交失败：{why}");
    pump_to_snap(&erx, &hub, 2, Duration::from_secs(15));

    // 取消自己的第一个（没开始跑，直接变「取消」）
    let (ok, why) = a.cancel(vec!["k::6301@PC-A".into()]);
    assert!(ok, "取消自己的任务失败了：{why}");

    // 移除自己的第二个
    let (ok, why) = a.remove(vec!["k::6302@PC-A".into()]);
    assert!(ok, "移除自己的任务失败了：{why}");

    // 队列最终只剩被取消的那个
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = Vec::new();
    while Instant::now() < deadline {
        last = pump_to_snap(&erx, &hub, 0, Duration::from_millis(500));
        if last.len() == 1 && last[0].status == JobStatus::Canceled.label() {
            break;
        }
    }
    assert_eq!(
        last.len(),
        1,
        "移除没生效，队列还有 {} 条：{:?}",
        last.len(),
        ids_of(&last)
    );
    assert_eq!(last[0].id, "k::6301@PC-A");
    assert_eq!(last[0].status, JobStatus::Canceled.label());

    eng.send(Cmd::Shutdown);
}

/// 老版本 worker（Hello 里没有 `role` 字段）仍然被当成 worker 接入——
/// 这是「worker 机器不用跟着升级」的底线，退化了整批机器就得跟着换 exe。
#[test]
fn live_old_worker_without_role_still_joins() {
    let port = 17935;
    let Ok((hub, _rx)) = Hub::start(port, "") else {
        return;
    };
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let mut w = s.try_clone().unwrap();
    // 手写 JSON：v2 时代的 Hello，没有 role 字段
    let hello = format!(
        "{{\"t\":\"hello\",\"seq\":0,\"ver\":{PROTO},\"host\":\"OLD-WS\",\"slots\":1,\
          \"houdini\":[\"22.0.429\"],\"token\":\"\",\"resume\":[]}}"
    );
    let _ = writeln!(w, "{hello}");
    let _ = w.flush();

    let mut r = BufReader::new(s);
    let mut line = String::new();
    let _ = r.read_line(&mut line);
    let msg: Msg = serde_json::from_str(line.trim()).expect("回的不是 JSON");
    assert!(
        matches!(msg, Msg::Welcome { .. }),
        "老 worker 没被当成 worker 接入：{msg:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && hub.online_count() == 0 {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(hub.online_count(), 1, "老 worker 没进在线池");
    hub.stop();
}

// ───────────────────── 操作端链路（client.rs）─────────────────────
//
// 上面那批用例测的是「Hub ↔ worker」，这里测「操作端 ↔ 调度中心」：
// 真实 Engine + 真实 Hub + 真 `client::Client`（不过是同进程内的对象，
// 不需要另起 GUI 进程——操作端本身没有窗口逻辑，链路全在 client.rs 里）。

/// 一直抽事件直到 `Link{connected}` 等于 want，返回途中攒下的日志。
fn wait_link(rx: &Receiver<Event>, want: bool, wait: Duration) -> (bool, Vec<String>) {
    let deadline = Instant::now() + wait;
    let mut logs = Vec::new();
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            match ev {
                Event::Link { connected, .. } if connected == want => return (true, logs),
                Event::Log(l) => logs.push(l),
                _ => {}
            }
        }
    }
    (false, logs)
}

/// 抽事件直到队列里出现某个 id；返回 (找到了吗, 那次快照)。
fn wait_job(rx: &Receiver<Event>, id: &str, wait: Duration) -> (bool, Vec<JobView>, Vec<String>) {
    let deadline = Instant::now() + wait;
    let mut logs = Vec::new();
    let mut last = Vec::new();
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            match ev {
                Event::Queue(v) => {
                    last = v;
                    if last.iter().any(|j| j.id == id) {
                        return (true, last, logs);
                    }
                }
                Event::Log(l) => logs.push(l),
                _ => {}
            }
        }
    }
    (false, last, logs)
}

/// 起一套「引擎 + Hub」，返回引擎（操作端提交要落到它上面）。
///
/// 这里必须自己当一遍「界面的角色」：真程序里 `Event::Queue` 会被事件泵
/// 喂给 `hub.push_snapshot()`，操作端才看得到队列。少了这一步，引擎把任务
/// 加进去了，快照却永远是空的。
fn scheduler(tag: &str, port: u16) -> (Engine, Arc<Hub>) {
    let dir = std::env::temp_dir().join("hrq-live").join(tag).join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let (hub, hrx) = Hub::start(port, "").expect("起不来 Hub");
    {
        let hub = hub.clone();
        thread::spawn(move || {
            for ev in erx {
                if let Event::Queue(views) = ev {
                    let running = views
                        .iter()
                        .any(|v| v.status == JobStatus::Running.label());
                    hub.push_snapshot(&views, running);
                }
            }
        });
    }
    eng.send(Cmd::AttachHub(hub.clone(), hrx));
    (eng, hub)
}

/// 操作端连上 → 拿到快照 → 提交一个任务 → 快照里出现它，且 owner 是本机。
#[test]
fn live_client_link_submits_into_shared_queue() {
    let port = 17941;
    let hip = fake_hip("client-submit");
    let (eng, hub) = scheduler("client-submit", port);

    let (ctx, crx) = std::sync::mpsc::channel::<Event>();
    let c = crate::client::Client::start(
        format!("127.0.0.1:{port}"),
        String::new(),
        "PC-T".into(),
        ctx,
    );
    let (ok, logs) = wait_link(&crx, true, Duration::from_secs(15));
    assert!(ok, "操作端没连上：{}", logs.join("\n"));
    assert!(c.is_connected());

    let spec = JobSpec {
        id: format!("sh010::/out/geo_cache@PC-T"),
        owner: String::new(), // 客户端自报会被服务端覆盖，这里故意留空
        project_key: "sh010".into(),
        hip: hip.clone(),
        hython: fake_hython().unwrap(),
        houdini: "22.0.429".into(),
        shot: "sh010".into(),
        node_path: "/out/geo_cache".into(),
        node_type: "rop_geometry".into(),
        category: Category::Cache,
        output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
        frames: FrameSet::parse("1001-1010").unwrap(),
        sequential: false,
    };
    c.submit(&[spec]);

    let (found, views, logs2) = wait_job(&crx, "sh010::/out/geo_cache@PC-T", Duration::from_secs(15));
    assert!(found, "提交的任务没进队列：{}", logs2.join("\n"));
    let v = views.iter().find(|j| j.id == "sh010::/out/geo_cache@PC-T").unwrap();
    assert_eq!(v.owner, "PC-T", "owner 没被服务端盖章成提交者");
    assert_eq!(v.spec_frames, "1001-1010", "帧集合没带过去：{}", v.spec_frames);

    // 「取消全部」只能取消自己的：快照里只有自己这一条
    assert_eq!(c.my_jobs(), vec!["sh010::/out/geo_cache@PC-T".to_string()]);
    eng.send(Cmd::Shutdown);
    hub.stop();
}

/// 越权：B 机取消 A 机提交的任务，必须被拒绝（靠 Ack 回话）。
#[test]
fn live_client_link_cannot_cancel_others() {
    let port = 17942;
    let hip = fake_hip("client-deny");
    let (eng, hub) = scheduler("client-deny", port);

    let (atx, arx) = std::sync::mpsc::channel::<Event>();
    let a = crate::client::Client::start(format!("127.0.0.1:{port}"), String::new(), "PC-A".into(), atx);
    assert!(wait_link(&arx, true, Duration::from_secs(15)).0, "A 没连上");

    let (btx, brx) = std::sync::mpsc::channel::<Event>();
    let b = crate::client::Client::start(format!("127.0.0.1:{port}"), String::new(), "PC-B".into(), btx);
    assert!(wait_link(&brx, true, Duration::from_secs(15)).0, "B 没连上");

    let id = "sh010::/out/geo_cache@PC-A";
    a.submit(&[JobSpec {
        id: id.into(),
        owner: String::new(),
        project_key: "sh010".into(),
        hip,
        hython: fake_hython().unwrap(),
        houdini: "22.0.429".into(),
        shot: "sh010".into(),
        node_path: "/out/geo_cache".into(),
        node_type: "rop_geometry".into(),
        category: Category::Cache,
        output: "$HIP/geo/cache.$F4.bgeo.sc".into(),
        frames: FrameSet::parse("1001-1005").unwrap(),
        sequential: false,
    }]);
    assert!(wait_job(&arx, id, Duration::from_secs(15)).0, "A 的任务没进队列");
    assert!(wait_job(&brx, id, Duration::from_secs(15)).0, "B 没看到 A 的任务");

    b.cancel(vec![id.to_string()]);
    // 等 B 收到「被拒」的日志
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut said_no = false;
    while Instant::now() < deadline && !said_no {
        if let Ok(ev) = brx.recv_timeout(Duration::from_millis(100)) {
            if let Event::Log(l) = ev {
                if l.contains("拒绝") || l.contains("只能由提交者") {
                    said_no = true;
                }
            }
        }
    }
    assert!(said_no, "B 越权取消 A 的任务，服务端没有拒绝");
    // 任务还在（没被真的取消掉）
    assert!(b.my_jobs().is_empty(), "B 不该有任何自己的任务");

    eng.send(Cmd::Shutdown);
    hub.stop();
}

/// 调度中心没了再起来：操作端应该自己退避重连并重新拿到快照。
#[test]
fn live_client_link_reconnects_after_master_restart() {
    let port = 17943;
    let (eng, hub) = scheduler("client-reconnect", port);

    let (ctx, crx) = std::sync::mpsc::channel::<Event>();
    let c = crate::client::Client::start(format!("127.0.0.1:{port}"), String::new(), "PC-R".into(), ctx);
    assert!(wait_link(&crx, true, Duration::from_secs(15)).0, "第一次没连上");

    // 关掉调度中心 → 客户端应该发现断开
    hub.stop();
    let (down, logs) = wait_link(&crx, false, Duration::from_secs(10));
    assert!(down, "调度中心关了，操作端还以为连着：{}", logs.join("\n"));

    // 起来一个新的（同端口）。accept 循环要一点时间才会放掉端口，重试几轮
    let mut hub2 = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Ok((h, hrx)) = Hub::start(port, "") {
            eng.send(Cmd::AttachHub(h.clone(), hrx));
            hub2 = Some(h);
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let Some(hub2) = hub2 else {
        panic!("同端口起不来第二个调度中心（端口没释放）");
    };

    // 客户端退避是 1s → 2s → 4s…，给足时间自己回来
    let (up, logs) = wait_link(&crx, true, Duration::from_secs(20));
    assert!(up, "调度中心回来了，操作端没自动重连：{}", logs.join("\n"));
    assert!(c.is_connected());

    eng.send(Cmd::Shutdown);
    hub2.stop();
}

/// 等设备列表里某台机器的槽位变成指定值。
fn wait_slots(
    hub: &Arc<Hub>,
    rx: &Receiver<HubEvent>,
    host: &str,
    want: u32,
    wait: Duration,
) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if hub
            .views()
            .iter()
            .any(|v| v.host == host && v.online && v.slots == want)
        {
            return true;
        }
        let _ = rx.recv_timeout(Duration::from_millis(200));
    }
    false
}

/// 等某台机器掉线。
fn wait_offline(rx: &Receiver<HubEvent>, host: &str, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Ok(HubEvent::Offline { host: h, .. }) = rx.recv_timeout(Duration::from_millis(200))
        {
            if h == host {
                return true;
            }
        }
    }
    false
}

/// 「本机加入渲染队列」那条 worker 连接（操作端模式下由界面开出来）。
///
/// 不测渲染——`--worker` 子进程的用例已经覆盖了同一条执行链路。这里盯的是
/// **生命周期**：起得来、报的名字是调用方给的、改并发会同步给主控、
/// 关掉能断干净、而且能再开一次（用户会反复点这个开关）。
#[test]
fn live_local_worker_join_stop_rejoin() {
    let port = 17944;
    let Ok((hub, rx)) = Hub::start(port, "TKL") else {
        eprintln!("端口 {port} 被占用，跳过");
        return;
    };
    let addr = format!("127.0.0.1:{port}");

    let w = LocalWorker::spawn(&addr, 2, "TKL", "OPS-PC");
    let v = wait_online(&rx, Duration::from_secs(20)).expect("本机 worker 没上线");
    // 名字必须用调用方给的：操作端提交任务时记的 owner 也是它，
    // 两边不一致的话设备面板和任务卡片看着像两台机器
    assert_eq!(v.host, "OPS-PC");
    assert_eq!(v.slots, 2);

    // 改并发：主控要立刻按新数派活，否则改小之后它还会照旧往这台压块
    w.set_slots(3);
    assert!(
        wait_slots(&hub, &rx, "OPS-PC", 3, Duration::from_secs(10)),
        "槽位没同步给主控：{:?}",
        hub.views()
            .iter()
            .map(|v| (v.host.clone(), v.slots))
            .collect::<Vec<_>>()
    );

    w.stop();
    assert!(
        wait_offline(&rx, "OPS-PC", Duration::from_secs(10)),
        "关掉开关后连接没断"
    );
    assert!(!hub.views().iter().any(|v| v.host == "OPS-PC" && v.online));

    // 再开一次：同端口、同名重连，设备列表不能因此多出一行
    let w2 = LocalWorker::spawn(&addr, 1, "TKL", "OPS-PC");
    assert!(
        wait_online(&rx, Duration::from_secs(20)).is_some(),
        "重新加入没上线"
    );
    let rows = hub.views().iter().filter(|v| v.host == "OPS-PC").count();
    assert_eq!(rows, 1, "重连后设备列表多了一行：{rows}");
    w2.stop();
    hub.stop();
}

/// 本机退出渲染队列：帧全派给远端，本机一条都不跑。
///
/// 这是「本机是否加入渲染队列」的语义保证——关掉之后本机只当调度台，
/// 不能再偷偷起 hython。所以既查标签（不含本机），也查日志（没有本地「开始：」）。
#[test]
fn live_local_opt_out_runs_only_on_workers() {
    let (Some(exe), Some(hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let hip = fake_hip("optout");
    let (eng, erx, _hub, _w) = rig("optout", 17946, &exe, &hy);
    // 关本地算力要在提交之前：之后就只看远端
    eng.send(Cmd::SetLocalJoin(false));
    let frames = FrameSet::parse("9801-9820").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::5600", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Success, Duration::from_secs(180));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Success.label(),
        "日志：\n{}",
        logs.join("\n")
    );
    assert_eq!(j.frames, "20 / 20 帧");
    assert_ne!(j.host, "多机 2", "本机也出力了：标签 {}", j.host);

    let text = logs.join("\n");
    assert!(text.contains("派给"), "没有派给远端的记录：\n{text}");
    assert!(
        !text.contains("开始："),
        "本机退出队列后还在本地跑：\n{text}"
    );
    eng.send(Cmd::Shutdown);
}

/// 口令不对时本机 worker 只停自己，不能把界面进程带走。
/// 这两处原本是 `process::exit(2/3)`：跑成 `--worker` 没问题，但同一条代码
/// 现在也跑在界面进程里，exit 一下用户整个程序就没了。
#[test]
fn live_local_worker_wrong_token_does_not_kill_caller() {
    let port = 17945;
    let Ok((hub, rx)) = Hub::start(port, "RIGHT") else {
        eprintln!("端口 {port} 被占用，跳过");
        return;
    };
    let _w = LocalWorker::spawn(&format!("127.0.0.1:{port}"), 1, "WRONG", "OPS-BAD");
    // 主控会拒（发 Denied）并断开；这个测试进程还活着就是通过
    let _ = wait_online(&rx, Duration::from_secs(5));
    assert!(
        !hub.views().iter().any(|v| v.host == "OPS-BAD"),
        "口令不对的机器不该出现在设备列表里"
    );
    hub.stop();
}

// ===================== 空缓存必须判失败 =====================
//
// render.py 在全部帧都发过 ##DONE 之后才报「空缓存」失败：
// 本地 WResult::Fail / 远端 DoneKind::Fail 若只把状态放回 Queued，
// 调度段的「Queued + all_done → Success」会立刻把它洗成成功，重试也没帧可跑。
// 这两个用例锁住「必须 Failed，且不能显示成功」。

#[test]
fn live_engine_empty_cache_local_fails_not_success() {
    let Some(hy) = empty_cache_hython() else {
        return;
    };
    let dir = std::env::temp_dir()
        .join("hrq-live")
        .join("empty-cache-local")
        .join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let hip = fake_hip("empty-cache-local");
    let frames = FrameSet::parse("9961-9962").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::5999", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Failed, Duration::from_secs(60));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Failed.label(),
        "空缓存被报成功（status={}, progress={}）：\n{}",
        j.status,
        j.progress,
        logs.join("\n")
    );
    assert!(
        j.message.contains("缓存内容是空的"),
        "失败原因没透出来：{:?}",
        j.message
    );
    eng.send(Cmd::Shutdown);
}

#[test]
fn live_engine_empty_cache_remote_fails_not_success() {
    let (Some(exe), Some(_hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let Some(bad) = empty_cache_hython() else {
        return;
    };
    let hip = fake_hip("empty-cache-remote");
    let (eng, erx, _hub, _w) = rig("empty-cache-remote", 17952, &exe, &bad);
    let frames = FrameSet::parse("9971-9972").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::6000", &hip, &bad, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Failed, Duration::from_secs(90));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Failed.label(),
        "远端空缓存被报成功（status={}, progress={}）：\n{}",
        j.status,
        j.progress,
        logs.join("\n")
    );
    assert!(
        j.message.contains("缓存内容是空的"),
        "失败原因没透出来：{:?}",
        j.message
    );
    eng.send(Cmd::Shutdown);
}

// ===================== 旧缓存不能冒充本次成功 =====================
//
// 输出路径上已有上一次渲染留下的旧缓存（≥1KB）时，如果本次静默没写盘，
// 只查「存在 + 非 0 字节」会判成功。render.py 现在渲染前后对比输出签名：
// 旧文件原封不动 → Failed（提示未更新）；正常覆写（同大小、仅 mtime 变）→ Success。

#[test]
fn live_engine_old_cache_untouched_fails_not_success() {
    let Some(hy) = untouched_cache_hython() else {
        return;
    };
    let dir = std::env::temp_dir()
        .join("hrq-live")
        .join("old-cache-untouched")
        .join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let hip = fake_hip("old-cache-untouched");
    for f in [9981, 9982] {
        seed_old_cache(f);
    }
    let frames = FrameSet::parse("9981-9982").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::6100", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Failed, Duration::from_secs(60));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Failed.label(),
        "旧缓存被当成成功（status={}, progress={}）：\n{}",
        j.status,
        j.progress,
        logs.join("\n")
    );
    assert!(
        j.message.contains("未更新"),
        "失败原因没透出来：{:?}",
        j.message
    );
    // 旧文件原封不动
    assert_eq!(
        std::fs::read(cache_out_path(9981)).unwrap(),
        b"old!".repeat(512),
        "失败时旧缓存不该被破坏"
    );
    eng.send(Cmd::Shutdown);
}

#[test]
fn live_engine_old_cache_overwrite_succeeds() {
    let Some(hy) = fake_hython() else {
        return;
    };
    let dir = std::env::temp_dir()
        .join("hrq-live")
        .join("old-cache-overwrite")
        .join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let hip = fake_hip("old-cache-overwrite");
    for f in [9983, 9984] {
        seed_old_cache(f);
    }
    let frames = FrameSet::parse("9983-9984").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::6101", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Success, Duration::from_secs(60));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Success.label(),
        "旧缓存正常覆写被误判失败（status={}, progress={}, message={:?}）：\n{}",
        j.status,
        j.progress,
        j.message,
        logs.join("\n")
    );
    // 同大小 2048 字节、仅 mtime 变：必须靠签名对比放行，且磁盘上是新内容
    for f in [9983, 9984] {
        let got = std::fs::read(cache_out_path(f)).unwrap();
        assert_eq!(got.len(), 2048);
        assert!(got.starts_with(b"fake"), "第 {f} 帧文件没被覆写");
    }
    eng.send(Cmd::Shutdown);
}

// ===================== 多分片：失败分片不能把整任务洗成成功 =====================
//
// 40 帧两个分片：低帧分片（<=9940）空缓存失败，高帧分片正常成功。
// 旧逻辑只在整任务 all_done 时清完成帧：失败分片已报的 DONE 留在 done 里，
// 高帧分片跑完 → all_done 成立 → 调度段/Ok 分支直接把任务改成 Success，
// 空缓存分片永远补不回来。现在必须按失败批次回滚并最终 Failed。

#[test]
fn live_engine_empty_cache_one_chunk_does_not_wash_success() {
    let (Some(exe), Some(_hy)) = (worker_exe(), fake_hython()) else {
        return;
    };
    let Some(bad) = split_empty_hython("empty-cache-split", 9940) else {
        return;
    };
    let hip = fake_hip("empty-cache-split");
    let (eng, erx, hub, _w) = rig("empty-cache-split", 17956, &exe, &bad);
    // 第二台 worker 用不同主机名：失败分片被拉黑后，重试才会落到另一台
    let _w2 = spawn_named_worker(&exe, &bad, 17956, "", 1, "0.05", "TEST-W2");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && hub.online_count() < 2 {
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(hub.online_count(), 2, "第二台 worker 没上线");

    eng.send(Cmd::SetRetries(1));
    eng.send(Cmd::SetLocalJoin(false));
    let frames = FrameSet::parse("9921-9960").unwrap();
    eng.send(Cmd::SetJobs(vec![job("k::6002", &hip, &bad, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Failed, Duration::from_secs(120));
    let j = views.first().expect("队列空了");
    let text = logs.join("\n");
    assert_eq!(
        j.status,
        JobStatus::Failed.label(),
        "失败分片把整个任务洗成了成功（status={}, progress={}, message={:?}）：\n{}",
        j.status,
        j.progress,
        j.message,
        text
    );
    assert!(
        j.message.contains("缓存内容是空的"),
        "失败原因没透出来：{:?}\n{}",
        j.message,
        text
    );
    assert!(
        text.contains("回滚本批"),
        "失败分片的完成帧没有被回滚：\n{}",
        text
    );
    eng.send(Cmd::Shutdown);
}

// ===================== FINISH 到了但漏 DONE：不能无限重跑 =====================
//
// 假 hython 把 ##DONE 全过滤掉：脚本写盘正常、退出码 0、##FINISH 也发了。
// 旧逻辑 Ok 但帧没收齐时把状态放回 Queued 且不涨 attempts → 同一批帧
// 反复重派、永远跑不完。现在应按失败计次，超过重试次数转 Failed。

#[test]
fn live_engine_missing_done_lines_fails_bounded() {
    let Some(hy) = drop_done_hython() else {
        return;
    };
    let dir = std::env::temp_dir()
        .join("hrq-live")
        .join("missing-done")
        .join("appdata");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open_at(&dir.join("state.db")).unwrap();
    let (etx, erx) = std::sync::mpsc::channel::<Event>();
    let eng = Engine::spawn(etx, db);
    let hip = fake_hip("missing-done");
    let frames = FrameSet::parse("9991-9992").unwrap();
    eng.send(Cmd::SetRetries(1));
    eng.send(Cmd::SetJobs(vec![job("k::6003", &hip, &hy, frames)]));
    eng.send(Cmd::Start);

    let (views, logs) = pump_until(&erx, JobStatus::Failed, Duration::from_secs(60));
    let j = views.first().expect("队列空了");
    assert_eq!(
        j.status,
        JobStatus::Failed.label(),
        "漏 DONE 帧的任务没有收敛到失败（status={}, progress={}）：\n{}",
        j.status,
        j.progress,
        logs.join("\n")
    );
    assert!(
        j.message.contains("漏报帧"),
        "失败原因没透出来：{:?}",
        j.message
    );
    eng.send(Cmd::Shutdown);
}
