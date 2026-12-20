#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
render.py — 在 hython 中按帧执行缓存/渲染，逐帧回报进度，支持断点续渲。

用法:
    hython render.py <hip> --node /out/geo_cache --plan plan.json [--cancel cancel.flag]

plan.json: {"frames": [1,2,3,10,11]}

输出标记（Rust 侧解析）:
    ##BOOT                          进程已启动
    ##READY                         工程加载完成，节点已定位
    ##PREFLIGHT <reason>            预检未通过
    ##FRAME <f>                     开始渲染某帧
    ##DONE <f>                      某帧完成
    ##FAIL <reason>                 致命错误
    ##FINISH                        全部完成

退出码: 0 成功 / 2 预检失败 / 3 渲染失败 / 4 被取消
"""
import sys
import os
import json
import re
import time
import uuid
import argparse

sys.stdout.reconfigure(encoding="utf-8", errors="replace")
sys.stderr.reconfigure(encoding="utf-8", errors="replace")

PATH_PARMS = [
    "sopoutput", "filename", "picture", "vm_picture",
    "RS_outputFileNamePrefix", "ar_picture", "outputpath",
    "file", "usdfile", "lopoutput", "output",
]

MIN_FREE_BYTES = 500 * 1024 * 1024  # 低于 500MB 拒绝开渲

# 缓存类节点类型（与 analyze.py 的 CACHE_TYPES 对齐）：只有这类节点做
# 「输出必须落盘、且不能全是极小文件」的强校验。
CACHE_TYPES = {
    "rop_geometry", "rop_alembic", "filecache", "filecache::2.0",
    "rop_usd", "usd_rop", "rop_fbx", "rop_gltf", "rop_bgeo", "geometry",
}
CACHE_TYPE_PREFIXES = ("filecache", "rop_geometry", "rop_alembic")
CACHE_EXTS = (".bgeo", ".bgeo.sc", ".geo", ".abc", ".usd", ".usdz",
              ".fbx", ".gltf", ".glb")
# 空的 bgeo.sc 约 900 字节；整段缓存全部低于这个大小等于什么都没缓存出来
EMPTY_CACHE_BYTES = 1024


def emit(tag, *rest):
    msg = tag + ((" " + " ".join(str(r) for r in rest)) if rest else "")
    print(msg, flush=True)


def get_output_path(node, frame):
    import hou
    try:
        # 先切帧再求值：$F/$F4 这类变量由当前帧展开
        hou.setFrame(frame)
    except Exception:
        pass
    for name in PATH_PARMS:
        p = node.parm(name)
        if p is None:
            continue
        try:
            raw = p.eval()
        except Exception:
            try:
                raw = p.evalAsString()
            except Exception:
                continue
        if not raw:
            continue
        try:
            expanded = hou.expandString(str(raw))
        except Exception:
            expanded = str(raw)
        if expanded:
            return name, expanded
    return None, None


# 帧号变量：$F / $F4 / ${F} / ${F4}
_FRAME_VAR_RE = re.compile(r"\$F\d*|\$\{F\d*\}")
# 标准缓存输出：扩展名前的任意位数帧号（.1.bgeo / .0001.bgeo.sc / .0001.vdb）
_FRAME_TAIL_RE = re.compile(
    r"\.(\d+)(\.(?:bgeo|geo|abc|vdb|usd|usda|usdc|usdz|fbx|gltf|glb)"
    r"(?:\.sc|\.gz)?)$",
    re.IGNORECASE,
)


def has_frame_var(s):
    return bool(s and _FRAME_VAR_RE.search(s))


def _frame_token(width):
    """按展开后的数字宽度还原 $F 模板：1 位用 $F，2~4 位用 $F2/$F3/$F4。"""
    if 2 <= width <= 4:
        return "$F%d" % width
    return "$F"


def derive_frame_template(outval, frame):
    """把某帧的展开路径还原成带 $F 的模板（给缓存代理 ROP 逐帧写盘用）。

    以前只认 4 位帧号：$F（cache.1.bgeo.sc）或 $F3、帧号 >=10000 会把模板
    原样留下来，代理 ROP 每帧都写同一个文件、逐帧覆盖。这里按实际位数还原：
      1) 标准缓存扩展名前紧跟的数字段（宽度即补零位数）；
      2) 兜底：文件名里值等于当前帧号的数字段（优先更长的补零形式）。
    还原不出帧变量时返回原值，由调用方对多帧直接判失败。
    """
    m = _FRAME_TAIL_RE.search(outval)
    if m:
        return outval[:m.start()] + "." + _frame_token(len(m.group(1))) + m.group(2)
    base = os.path.basename(outval)
    cands = []
    for mt in re.finditer(r"\d+", base):
        try:
            if int(mt.group(0)) == abs(int(frame)):
                cands.append(mt)
        except Exception:
            continue
    if not cands:
        return outval
    # 更长的数字段优先（0001 优先于 1），同长度取更靠后的
    mt = max(cands, key=lambda x: (len(x.group(0)), x.start()))
    prefix_len = len(outval) - len(base)
    return (
        outval[:prefix_len]
        + base[: mt.start()]
        + _frame_token(len(mt.group(0)))
        + base[mt.end():]
    )


def is_cache_node(node):
    """缓存类节点判定：与 analyze.py 的类型白名单对齐，SOP 层节点按缓存处理。"""
    try:
        tname = node.type().name().lower()
    except Exception:
        tname = ""
    if tname in CACHE_TYPES or tname.startswith(CACHE_TYPE_PREFIXES):
        return True
    try:
        import hou
        if isinstance(node, hou.SopNode):
            return True
    except Exception:
        pass
    return False


def looks_like_cache_path(path):
    low = (path or "").lower()
    return any(low.endswith(ext) for ext in CACHE_EXTS)


# 目录型输出的子项快照上限：别让超大目录拖慢每帧校验
DIR_SIG_MAX = 400


def path_signature(path):
    """输出路径的轻量指纹（渲染前后对比用），返回 (kind, value)。

    只要这次渲染真的写过盘，文件/目录的 mtime_ns 或大小必然变化；
    旧文件原封不动时签名完全相同——用来抓「旧缓存冒充本次成功」。
    """
    try:
        st = os.stat(path)
    except OSError:
        return ("none", None)
    if os.path.isdir(path):
        items = []
        try:
            with os.scandir(path) as it:
                for i, ent in enumerate(it):
                    if i >= DIR_SIG_MAX:
                        items.append(("", 0, 0))
                        break
                    try:
                        es = ent.stat()
                        items.append((ent.name, es.st_mtime_ns, es.st_size))
                    except OSError:
                        pass
            items.sort(key=lambda x: x[0])
        except OSError:
            pass
        return ("dir", (st.st_mtime_ns, tuple(items)))
    return ("file", (st.st_mtime_ns, st.st_size))


def same_output_path(a, b):
    if not a or not b:
        return False
    try:
        return os.path.normcase(os.path.abspath(a)) == \
            os.path.normcase(os.path.abspath(b))
    except Exception:
        return a == b


def verify_output_file(path, frame, prev=None):
    """校验该帧输出由**本次渲染**重新落盘。返回 (ok, msg, size)。

    path 为空时返回 (True, None, None)（无法校验）。
    prev 是渲染前抓的 path_signature(path)：旧文件原封不动（签名不变）
    说明这次渲染根本没写出新东西，不能拿上一次的旧缓存冒充成功。
    文件缺失 / 未更新 / 0 字节都判失败：以前 render() 不抛异常就当成功，
    静默没写盘也发 ##DONE。
    """
    if not path:
        return True, None, None
    if "$" in path:
        return False, "帧 %d 输出路径存在未展开变量: %s" % (frame, path), None
    # 网络盘 / 后台刷盘可能有短暂延迟：缺失或未更新时轮询一会儿再判失败
    try:
        wait_s = float(os.environ.get("HRQ_OUTPUT_WAIT_SEC", "2.0"))
    except Exception:
        wait_s = 2.0
    deadline = time.time() + max(0.0, wait_s)
    cur = path_signature(path)
    while cur[0] == "none" or (
            prev is not None and prev[0] != "none" and cur == prev):
        if time.time() >= deadline:
            if cur[0] == "none":
                return False, "帧 %d 未生成输出文件: %s" % (frame, path), None
            return False, (
                "帧 %d 输出文件未更新，仍是上一次渲染的旧文件: %s"
                % (frame, path)
            ), None
        time.sleep(0.1)
        cur = path_signature(path)
    if cur[0] == "dir":
        return True, None, None
    try:
        size = os.path.getsize(path)
    except Exception as e:
        return False, "帧 %d 输出文件无法读取大小: %s (%s)" % (frame, path, e), None
    if size <= 0:
        return False, "帧 %d 输出文件为空(0 字节): %s" % (frame, path), 0
    return True, None, size


def preflight(node, frames):
    """返回 (ok, reason)。检查输出目录可写、磁盘空间、未展开变量。

    帧数很多时做等比抽样（首/尾 + 均匀采样）：每帧都 setFrame + 求值路径
    在单目录上万帧时会空转很久，而首尾已足够覆盖 $F 出现在目录里的情况。
    """
    import shutil

    if len(frames) > 48:
        step = max(1, (len(frames) - 1) // 46)
        probes = list(dict.fromkeys([frames[0], frames[-1]] + frames[::step]))
    else:
        probes = frames

    dirs = []
    seen = set()
    for f in probes:
        _pname, path = get_output_path(node, f)
        if not path:
            continue
        if "$" in path:
            return False, "帧 %d 的输出路径存在无法展开的变量: %s" % (f, path)
        outdir = os.path.dirname(os.path.abspath(path))
        if not outdir or outdir in seen:
            continue
        seen.add(outdir)
        dirs.append(outdir)
        if len(dirs) >= 32:
            break

    for outdir in dirs:
        try:
            os.makedirs(outdir, exist_ok=True)
        except Exception as e:
            return False, "无法创建输出目录 %s (%s)" % (outdir, e)

        # 探针文件名必须唯一：多台机器（或同一台机器的多个任务）同时预检同一个
        # 输出目录时，固定名字会互相抢文件，后到的那台会误报「目录不可写」。
        probe = os.path.join(
            outdir, ".hrq_write_test_%s" % uuid.uuid4().hex[:12]
        )
        try:
            with open(probe, "w") as fh:
                fh.write("ok")
            os.remove(probe)
        except Exception as e:
            return False, "输出目录不可写 %s (%s)" % (outdir, e)

        try:
            free = shutil.disk_usage(outdir).free
            if free < MIN_FREE_BYTES:
                return False, "磁盘空间不足: %s 剩余 %.1f GB" % (
                    outdir, free / 1024 ** 3)
        except Exception:
            pass

    return True, None


def disable_loadfromdisk(node):
    """把 SOP 缓存节点的「Load From Disk」关掉，返回是否真的改过。

    File Cache SOP（filecache::2.0）开着 Load From Disk 时，cook 出来的不是
    上游算出来的几何，而是「去磁盘读缓存文件」：新版本目录里还没有文件，读到的
    就是空几何。这时拿 geometry ROP 去「渲染」它，等于把空的 902 字节 bgeo
    写回缓存路径，整段缓存全是 0 点——正是「缓存出来都是空的」的原因。
    所以真正写缓存之前必须先关掉它，让节点去跑上游。
    """
    p = node.parm("loadfromdisk")
    if p is None:
        return False
    try:
        if not p.eval():
            return False
        p.set(0)
        return True
    except Exception:
        return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("hip")
    ap.add_argument("--node", required=True)
    ap.add_argument("--plan", required=True)
    ap.add_argument("--cancel", default=None)
    args = ap.parse_args()

    emit("##BOOT")

    try:
        with open(args.plan, "r", encoding="utf-8") as f:
            plan = json.load(f)
        frames = [int(x) for x in plan.get("frames", [])]
    except Exception as e:
        emit("##FAIL", "读取帧计划失败: %s" % e)
        return 3

    if not frames:
        emit("##FINISH")
        return 0

    import hou
    try:
        hou.hipFile.load(args.hip, suppress_save_prompt=True,
                         ignore_load_warnings=True)
    except Exception as e:
        emit("##FAIL", "加载工程失败: %s" % e)
        return 3

    try:
        hou.setUpdateMode(hou.updateMode.Manual)
    except Exception:
        pass

    node = hou.node(args.node)
    if node is None:
        emit("##FAIL", "工程中找不到节点 %s" % args.node)
        return 3

    emit("##READY")

    ok, reason = preflight(node, frames)
    if not ok:
        emit("##PREFLIGHT", reason)
        return 2

    # SOP 缓存节点：cook 之前先关掉 Load From Disk，否则节点不会去跑上游，
    # 只会读磁盘上已有的缓存（新版本目录里还没有文件 → 空几何），
    # 代理 ROP 再把这份空几何写回缓存路径，整段缓存都是 0 点。只改内存，不存 hip。
    if isinstance(node, hou.SopNode) and disable_loadfromdisk(node):
        emit("##NOTE",
             "节点原本是 Load From Disk 状态，已临时关闭后再缓存：%s" % node.path())

    # SOP 缓存节点（如 filecache::2.0）没有 render()，需要借一个临时
    # geometry ROP 指向它逐帧写盘；ROP/LOP 节点照旧直接 render()
    is_sop_cache = False
    try:
        is_sop_cache = isinstance(node, hou.SopNode) and not hasattr(node, "render")
    except Exception:
        is_sop_cache = False
    proxy = None
    if is_sop_cache:
        try:
            pname, outval = get_output_path(node, frames[0])
            if not outval:
                emit("##FAIL", "缓存节点没有可用的输出路径")
                return 3
            # 展开结果形如 ..._v1.0001.bgeo.sc，把帧号换回 $F 模板（任意位数）。
            template = derive_frame_template(outval, frames[0])
            if len(frames) > 1 and not has_frame_var(template):
                # 模板里没有帧变量：多帧会全部写到同一个文件、逐帧覆盖，
                # 后面还查不出来（每帧 mtime 都在变）。直接拒绝。
                emit(
                    "##FAIL",
                    "多帧缓存但输出路径里找不到可替换的帧号（$F 模板无效），"
                    "所有帧会写到同一个文件: %s" % outval,
                )
                return 3
            if not template:
                template = outval
            out_root = hou.node("/out")
            if out_root is None:
                emit("##FAIL", "工程中缺少 /out 容器，无法创建缓存代理")
                return 3
            proxy = out_root.createNode("geometry", "hrq_cache_proxy")
            proxy.parm("soppath").set(node.path())
            proxy.parm("sopoutput").set(template)
            try:
                proxy.parm("mkpath").set(1)
            except Exception:
                pass
            emit("##PROXY", node.path(), "->", template)
        except Exception as e:
            import traceback
            traceback.print_exc()
            emit("##FAIL", "创建缓存代理失败: %s" % e)
            return 3

    canceled = False
    sizes = []
    skip_verify = os.environ.get("HRQ_SKIP_OUTPUT_VERIFY") == "1"
    cache_like = proxy is not None or is_cache_node(node)
    if not cache_like:
        _pname, first_out = get_output_path(node, frames[0])
        cache_like = looks_like_cache_path(first_out)
    target = proxy if proxy is not None else node
    warned_no_path = False
    small_frames = []
    # 渲染节点默认不做强校验（各渲染器落盘时机/多文件输出差异大，避免误伤），
    # 需要时用 HRQ_VERIFY_RENDER=1 打开同一套「本次确实写盘」校验。
    verify_render = os.environ.get("HRQ_VERIFY_RENDER") == "1"
    do_verify = (cache_like or verify_render) and not skip_verify

    for f in frames:
        if args.cancel and os.path.exists(args.cancel):
            canceled = True
            break
        emit("##FRAME", f)
        # 渲染前给输出路径拍指纹：渲染后签名没变说明是上一次的旧缓存
        pre_path = None
        prev_sig = None
        if do_verify:
            _pname, pre_path = get_output_path(target, f)
            if pre_path:
                prev_sig = path_signature(pre_path)
        try:
            if proxy is not None:
                proxy.parm("f1").set(f)
                proxy.parm("f2").set(f)
                proxy.render(frame_range=(f, f))
            else:
                node.render(frame_range=(f, f))
        except Exception as e:
            import traceback
            traceback.print_exc()
            emit("##FAIL", "帧 %d 渲染失败: %s" % (f, e))
            return 3
        if do_verify:
            # 校验这一帧输出确实由本次渲染落盘，通过后才发 ##DONE；
            # 静默没写盘（render 不抛异常）与旧缓存未更新都在这里被拦下。
            _outname, outp = get_output_path(target, f)
            if not outp:
                if not warned_no_path:
                    warned_no_path = True
                    emit("##NOTE",
                         "无法解析节点输出路径，跳过输出文件校验：%s" % target.path())
            else:
                # 渲染前后解析到的路径不一致时（例如版本参数自增）没法比旧指纹，
                # 退回只校验存在且非空；路径一致才拿旧指纹拦截旧文件冒充。
                prev = prev_sig if same_output_path(pre_path, outp) else None
                ok, why, size = verify_output_file(outp, f, prev)
                if not ok:
                    emit("##FAIL", why)
                    return 3
                if size is not None:
                    sizes.append(size)
                    if size < EMPTY_CACHE_BYTES:
                        small_frames.append(f)
        emit("##DONE", f)

    if canceled:
        emit("##CANCELED")
        return 4

    # 空的 bgeo.sc 约 900 字节。整段缓存全都这么小，等于什么都没缓存出来，
    # 与其报「完成」让人后面渲染才发现没东西，不如当成失败喊出来。
    if cache_like and not skip_verify and sizes and all(
            s < EMPTY_CACHE_BYTES for s in sizes):
        emit("##FAIL",
             "全部 %d 帧的输出都小于 1KB，缓存内容是空的（请检查该节点上游"
             "是否有解算/几何数据，或 Load From Disk 是否仍未关闭）" % len(sizes))
        return 3
    # 只有一部分帧特别小：不直接判失败（可能合法小几何），但提醒一句
    if cache_like and not skip_verify and small_frames and len(small_frames) < len(sizes):
        shown = ", ".join(str(x) for x in small_frames[:8])
        more = " 等" if len(small_frames) > 8 else ""
        emit("##NOTE",
             "注意：有 %d/%d 帧的输出小于 1KB，可能是空缓存：帧 %s%s"
             % (len(small_frames), len(sizes), shown, more))

    emit("##FINISH")
    return 0


if __name__ == "__main__":
    sys.exit(main())
