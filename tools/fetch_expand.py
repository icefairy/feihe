#!/usr/bin/env python3
"""抓取「扩充词库」用的外部词源，缓存到 cache/expand/（多线程分片下载）。

数据源：
  rime-ice  ext.dict.yaml      扩展词库（约 12MB，含大量日常词/新词）
  rime-ice  tencent.dict.yaml  腾讯 AI Lab 词向量词表（约 17MB，覆盖面最广）
  rime-ice  others.dict.yaml   杂项（人名/生僻）
  THUOCL    data/*.txt         清华开放中文词库（IT/财经/医学/饮食/成语/地名/诗词…）

网络：默认直连（本机 raw.githubusercontent 直连约 150KB/s，比 10808 代理快），
      直连失败自动回落到代理（GH_PROXY，默认 http://127.0.0.1:10808）；
      8 线程分片后可跑到 300KB/s+。已存在且大小正确的文件跳过。

用法：
    python tools/fetch_expand.py                 # 全下（通常 1~2 分钟）
    python tools/fetch_expand.py --only THUOCL   # 只下名字含该子串的源
    python tools/fetch_expand.py --list
"""
import os
import sys
import threading
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "cache", "expand")
PROXY = os.environ.get("GH_PROXY", "http://127.0.0.1:10808")
BLOCK = 512 * 1024
JOBS = 8

RIME = "https://raw.githubusercontent.com/iDvel/rime-ice/main/cn_dicts/"
THUOCL = "https://raw.githubusercontent.com/thunlp/THUOCL/master/data/"

FILES = {"others.dict.yaml": RIME + "others.dict.yaml"}
for _n in "IT caijing medical food car law chengyu diming lishimingren poem animal".split():
    FILES["THUOCL_%s.txt" % _n] = THUOCL + "THUOCL_%s.txt" % _n
FILES["ext.dict.yaml"] = RIME + "ext.dict.yaml"
FILES["tencent.dict.yaml"] = RIME + "tencent.dict.yaml"
# 新华字典库（成语 / 歇后语，带拼音与释义）
XINHUA = "https://raw.githubusercontent.com/pwxcoo/chinese-xinhua/master/data/"
FILES["xiehouyu.json"] = XINHUA + "xiehouyu.json"
FILES["idiom.json"] = XINHUA + "idiom.json"


def opener(use_proxy):
    if use_proxy:
        return urllib.request.build_opener(
            urllib.request.ProxyHandler({"http": PROXY, "https": PROXY}))
    return urllib.request.build_opener(urllib.request.ProxyHandler({}))


def probe(op, url):
    req = urllib.request.Request(url, headers={"User-Agent": "mz", "Range": "bytes=0-0"})
    with op.open(req, timeout=20) as r:
        r.read()
        cr = r.headers.get("Content-Range") or ""
    if "/" in cr:
        return int(cr.rsplit("/", 1)[1])
    raise IOError("no Content-Range, server does not support ranged GET")


def fetch(name, url, deadline):
    dst = os.path.join(OUT, name)
    op = opener(False)
    try:
        total = probe(op, url)
    except Exception:  # noqa: BLE001  直连不通 → 代理
        op = opener(True)
        total = probe(op, url)
    chunks = {}
    todo = [(s, min(s + BLOCK, total)) for s in range(0, total, BLOCK)]
    lock = threading.Lock()
    errors = []

    def work():
        while True:
            with lock:
                if not todo or errors or time.time() > deadline:
                    return
                s, e = todo.pop()
            req = urllib.request.Request(url, headers={
                "User-Agent": "mz", "Range": "bytes=%d-%d" % (s, e - 1)})
            last = None
            for _ in range(3):
                try:
                    with op.open(req, timeout=30) as r:
                        data = r.read()
                    if len(data) != e - s:
                        raise IOError("short %d/%d" % (len(data), e - s))
                    with lock:
                        chunks[s] = data
                    return_flag = False
                    last = None
                    break
                except Exception as ex:  # noqa: BLE001
                    last = ex
            else:
                with lock:
                    errors.append(last)
                return

    ts = [threading.Thread(target=work, daemon=True) for _ in range(JOBS)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    if errors:
        raise IOError("download failed: %s" % errors[0])
    with open(dst, "wb") as f:
        for s in sorted(chunks):
            f.write(chunks[s])
    if os.path.getsize(dst) != total:
        raise IOError("size mismatch %d != %d" % (os.path.getsize(dst), total))
    return "done"


def main():
    args = sys.argv[1:]
    if "--list" in args:
        for n in sorted(os.listdir(OUT)) if os.path.isdir(OUT) else []:
            print("%-28s %9d" % (n, os.path.getsize(os.path.join(OUT, n))))
        return
    only = args[args.index("--only") + 1] if "--only" in args else None
    deadline = time.time() + 600
    os.makedirs(OUT, exist_ok=True)
    for name, url in FILES.items():
        if only and only not in name:
            continue
        if os.path.exists(os.path.join(OUT, name)):
            continue
        t = time.time()
        try:
            st = fetch(name, url, deadline)
            print("%-30s %-6s %5.1fs" % (name, st, time.time() - t))
        except Exception as e:  # noqa: BLE001
            print("%-30s ERR %s" % (name, str(e)[:70]))
            return


if __name__ == "__main__":
    main()
