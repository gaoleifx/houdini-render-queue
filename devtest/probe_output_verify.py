# -*- coding: utf-8 -*-
"""render.py 输出校验回归（假 hython，无需安装 Houdini）。

直接跑 python/render.py，覆盖：
  1. 正常缓存（每帧写出 >1KB）              -> 成功 ##FINISH
  2. 静默没写文件（HRQ_FAKE_NOFILE=1）       -> ##FAIL「未生成输出文件」且不发 ##DONE
  3. 0 字节文件（HRQ_FAKE_ZERO=1）           -> ##FAIL「为空(0 字节)」
  4. 极小文件空缓存（HRQ_FAKE_EMPTY=1）      -> ##FAIL「缓存内容是空的」（单帧也要查）
  5. 应急开关 HRQ_SKIP_OUTPUT_VERIFY=1       -> 恢复旧行为（成功）
  6. 渲染类节点（ifd）不参与缓存强校验       -> 缺文件也照旧成功

用法: python devtest/probe_output_verify.py
"""
import glob
import json
import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HYTHON = os.path.join(ROOT, "devtest", "inst", "22.0.429", "bin", "hython.bat")
RENDER = os.path.join(ROOT, "python", "render.py")
HIP = os.path.join(ROOT, "devtest", "out", "e2e.hip")

PATTERNS = [
    os.path.join(ROOT, "devtest", "out", "geo", "cache.*.bgeo.sc"),
    os.path.join(ROOT, "devtest", "out", "render", "beauty.*.exr"),
]


def clean():
    for pat in PATTERNS:
        for p in glob.glob(pat):
            try:
                os.remove(p)
            except OSError:
                pass


def run(node, frames, env_extra=None):
    fd, plan = tempfile.mkstemp(suffix=".json")
    os.close(fd)
    try:
        with open(plan, "w", encoding="utf-8") as f:
            json.dump({"frames": frames}, f)
        env = os.environ.copy()
        env["HRQ_OUTPUT_WAIT_SEC"] = "0"
        for k in ("HRQ_FAKE_NOFILE", "HRQ_FAKE_EMPTY", "HRQ_FAKE_ZERO",
                  "HRQ_SKIP_OUTPUT_VERIFY"):
            env.pop(k, None)
        env.update(env_extra or {})
        cp = subprocess.run(
            ["cmd", "/c", HYTHON, RENDER, HIP, "--node", node, "--plan", plan],
            capture_output=True, env=env,
        )
        out = (cp.stdout or b"").decode("utf-8", "replace") + \
              (cp.stderr or b"").decode("utf-8", "replace")
        return cp.returncode, out
    finally:
        try:
            os.remove(plan)
        except OSError:
            pass


def main():
    failed = []

    def check(name, cond, detail=""):
        print(("PASS  " if cond else "FAIL  ") + name + ("  " + detail if not cond else ""))
        if not cond:
            failed.append(name)

    # 1. 正常
    clean()
    rc, out = run("/out/geo_cache", [1, 2])
    check("正常缓存成功", rc == 0 and "##FINISH" in out and out.count("##DONE") == 2,
          "rc=%s out=%r" % (rc, out[-300:]))

    # 2. 静默没写文件
    clean()
    rc, out = run("/out/geo_cache", [1, 2], {"HRQ_FAKE_NOFILE": "1"})
    check("缺文件判失败", rc == 3 and "##FAIL" in out and "未生成输出文件" in out
          and "##DONE" not in out, "rc=%s out=%r" % (rc, out[-400:]))

    # 3. 0 字节
    clean()
    rc, out = run("/out/geo_cache", [1, 2], {"HRQ_FAKE_ZERO": "1"})
    check("0 字节判失败", rc == 3 and "为空(0 字节)" in out and "##DONE" not in out,
          "rc=%s out=%r" % (rc, out[-400:]))

    # 4. 极小文件空缓存（单帧也要查）
    clean()
    rc, out = run("/out/geo_cache", [1], {"HRQ_FAKE_EMPTY": "1"})
    check("单帧空缓存判失败", rc == 3 and "缓存内容是空的" in out,
          "rc=%s out=%r" % (rc, out[-400:]))

    # 5. 应急开关
    clean()
    rc, out = run("/out/geo_cache", [1, 2],
                  {"HRQ_FAKE_NOFILE": "1", "HRQ_SKIP_OUTPUT_VERIFY": "1"})
    check("跳过开关恢复旧行为", rc == 0 and "##FINISH" in out,
          "rc=%s out=%r" % (rc, out[-300:]))

    # 6. 渲染类节点不受影响
    clean()
    rc, out = run("/out/mantra_beauty", [10], {"HRQ_FAKE_NOFILE": "1"})
    check("渲染节点不做缓存强校验", rc == 0 and "##FINISH" in out,
          "rc=%s out=%r" % (rc, out[-300:]))

    print("----")
    if failed:
        print("FAILED:", ", ".join(failed))
        return 1
    print("ALL PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
