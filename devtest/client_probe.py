#!/usr/bin/env python3
"""最小操作端：连调度中心，提交任务 / 打印队列。

这是 `docs/multi-client.md` 里 P1 的协议验证工具，也方便手工试：
调度中心开着「开启多机」时，在另一台机器上跑它就能把任务塞进同一条队列。

用法：
    # 看队列
    python devtest/client_probe.py --master 127.0.0.1:7878 --token ABC123 --list

    # 提交一个任务（会真的进队列）
    python devtest/client_probe.py --master 127.0.0.1:7878 --token ABC123 \
        --submit --hip '\\\\nas\\proj\\sh010.hip' --node /out/geo_cache \
        --output '$HIP/geo/cache.$F4.bgeo.sc' --frames 1-40

协议见 src/remote.rs 的 Msg：一行一个 JSON，`t` 是消息类型。
"""

import argparse
import json
import socket
import sys
import time


class Client:
    def __init__(self, addr, token, host):
        h, _, p = addr.rpartition(':')
        self.sock = socket.create_connection((h or '127.0.0.1', int(p or 7878)), timeout=10)
        self.buf = b''
        self.seq = 0
        self.host = host
        self.token = token
        self.welcome = None
        self.greet()

    def send(self, msg):
        self.sock.sendall((json.dumps(msg) + '\n').encode())

    def recv(self, timeout=5.0):
        """读一条消息；超时返回 None。"""
        end = time.time() + timeout
        while True:
            while b'\n' in self.buf:
                line, _, self.buf = self.buf.partition(b'\n')
                line = line.strip()
                if not line:
                    continue
                try:
                    return json.loads(line.decode())
                except json.JSONDecodeError:
                    continue
            left = end - time.time()
            if left <= 0:
                return None
            self.sock.settimeout(left)
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                return None
            if not chunk:
                return None
            self.buf += chunk

    def next_seq(self):
        self.seq += 1
        return self.seq

    def greet(self):
        seq = self.next_seq()
        self.send({
            't': 'hello', 'seq': seq, 'ver': 2, 'host': self.host, 'slots': 0,
            'houdini': [], 'token': self.token, 'resume': [], 'role': 'client',
        })
        while True:
            m = self.recv(10)
            if m is None:
                raise SystemExit('调度中心没回话（口令错？端口不对？）')
            if m.get('t') == 'client_welcome':
                self.welcome = m
                return
            if m.get('t') == 'denied':
                raise SystemExit('被拒绝：%s' % m.get('why'))

    def ack(self, seq, timeout=10):
        while True:
            m = self.recv(timeout)
            if m is None:
                return None
            if m.get('t') == 'ack' and m.get('seq') == seq:
                return m

    def submit(self, jobs):
        seq = self.next_seq()
        self.send({'t': 'submit_jobs', 'seq': seq, 'jobs': jobs})
        return self.ack(seq)

    def cancel(self, ids):
        seq = self.next_seq()
        self.send({'t': 'cancel_jobs', 'seq': seq, 'ids': ids})
        return self.ack(seq)

    def remove(self, ids):
        seq = self.next_seq()
        self.send({'t': 'remove_jobs', 'seq': seq, 'ids': ids})
        return self.ack(seq)

    def ctrl(self, action):
        seq = self.next_seq()
        self.send({'t': 'queue_ctrl', 'seq': seq, 'action': action})
        return self.ack(seq)

    def wait_queue(self, timeout=10):
        """等一份带任务的快照（接入时那份可能是空的）。"""
        end = time.time() + timeout
        last = self.welcome or {}
        while time.time() < end:
            m = self.recv(1.0)
            if m and m.get('t') == 'snapshot':
                last = m
                if m.get('jobs'):
                    return m
        return last


def print_queue(snap):
    jobs = snap.get('jobs') or []
    if not jobs:
        print('队列是空的')
        return
    print('%-28s %-8s %-10s %-12s %s' % ('id', '状态', '进度', '提交者', '机器'))
    for j in jobs:
        print('%-28s %-8s %-10s %-12s %s' % (
            j.get('id'), j.get('status'), j.get('frames', ''),
            j.get('owner') or '-', j.get('host') or '-'))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--master', default='127.0.0.1:7878')
    ap.add_argument('--token', default='')
    ap.add_argument('--host', default=None, help='报给调度中心的本机名（默认取主机名）')
    ap.add_argument('--list', action='store_true', help='打印队列后退出')
    ap.add_argument('--submit', action='store_true', help='提交一个任务')
    ap.add_argument('--cancel', nargs='*', default=None, help='取消这些任务 id')
    ap.add_argument('--remove', nargs='*', default=None, help='移除这些任务 id')
    ap.add_argument('--ctrl', choices=['start', 'pause', 'restart'], default=None)
    ap.add_argument('--hip', default='')
    ap.add_argument('--hython', default='')
    ap.add_argument('--houdini', default='22.0.429')
    ap.add_argument('--node', default='/out/geo_cache')
    ap.add_argument('--output', default='$HIP/geo/cache.$F4.bgeo.sc')
    ap.add_argument('--frames', default='1-10')
    ap.add_argument('--shot', default='sh010')
    ap.add_argument('--id', default=None, help='任务 id，默认按 key::node@host 生成')
    args = ap.parse_args()

    host = args.host or socket.gethostname().split('.')[0].upper()
    c = Client(args.master, args.token, host)

    if args.submit:
        key = args.shot
        jid = args.id or '%s::%s@%s' % (key, args.node, host)
        job = {
            'id': jid,
            'owner': host,
            'project_key': key,
            'hip': args.hip,
            'hython': args.hython,
            'houdini': args.houdini,
            'shot': args.shot,
            'node_path': args.node,
            'node_type': 'rop_geometry',
            'category': 'cache',
            'output': args.output,
            'frames': args.frames,
            'sequential': False,
        }
        a = c.submit([job])
        if a is None:
            print('没有回应')
            return 1
        print('提交 %s：%s' % (jid, '成功' if a.get('ok') else '失败（%s）' % a.get('why')))

    if args.cancel is not None:
        a = c.cancel(args.cancel)
        print('取消：%s' % ('成功' if a and a.get('ok') else '失败（%s）' % (a or {}).get('why')))
    if args.remove is not None:
        a = c.remove(args.remove)
        print('移除：%s' % ('成功' if a and a.get('ok') else '失败（%s）' % (a or {}).get('why')))
    if args.ctrl:
        a = c.ctrl(args.ctrl)
        print('%s：%s' % (args.ctrl, '成功' if a and a.get('ok') else '失败'))

    snap = c.wait_queue(8)
    print_queue(snap)
    print('\n（调度中心 %s，本机报的身份 %s）' % (c.welcome.get('master'), host))
    return 0


if __name__ == '__main__':
    sys.exit(main())
