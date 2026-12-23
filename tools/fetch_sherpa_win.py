#!/usr/bin/env python3
"""补齐 Windows 语音输入的 sherpa-onnx 运行时（约 18 MB / 架构，不进版本库）。

## 为什么用脚本

和 `tools/fetch_sherpa_libs.py`（Android 那份 .so）一个理由：这些是**构建输入**，
不是源码。放 git 里每次 clone 都背一遍。用脚本拉、用 SHA256 钉住版本。

## 文件来自哪里

GitHub release `k2-fsa/sherpa-onnx` v1.12.21 的 `win-x64-shared.tar.bz2` /
`win-x86-shared.tar.bz2`，只取三个 DLL：

    sherpa-onnx-c-api.dll           C API（`src/voice.rs` LoadLibrary 后 GetProcAddress）
    onnxruntime.dll                 依赖（会被系统从同目录加载）
    onnxruntime_providers_shared.dll

放到 `installer/voice/x64/` 和 `installer/voice/x86/`；`installer/feihe.nsi` 会把它们
（若存在）打进安装包，装到 `$INSTDIR\\sherpa\\{x64,x86}\\`。**没跑过这个脚本也能编
安装包**——只是没有语音输入（设置里会显示缺少运行时）。

> 模型（239 MB 的 `model_q8.onnx`）不在这里：它在 App 里按需下载
> （`src/voice.rs` 的 urlmon 下载），落盘在数据目录 `asr_sensevoice/`。

## 用法

    python tools/fetch_sherpa_win.py            # 下载并解出 DLL
    python tools/fetch_sherpa_win.py --verify   # 只校验
    python tools/fetch_sherpa_win.py --from DIR # 从本地已解包的目录拷（离线）
"""

import argparse
import hashlib
import os
import sys
import tarfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "installer", "voice")

VERSION = "v1.12.21"
PROXY = "http://127.0.0.1:10808"

# 架构 -> (release 资产文件名, 字节数, {DLL 名: (字节数, sha256)})
# x64 的哈希 2026-12-23 实拉后钉住；x86 同。
ARCHS = {
    "x64": (
        f"sherpa-onnx-{VERSION}-win-x64-shared.tar.bz2",
        21176430,
        {
            "sherpa-onnx-c-api.dll": (
                4011008,
                "5b13f528288b9ea63bed296b0b130bd30f3f3da7e84807b1172c5917c9e43979",
            ),
            "onnxruntime.dll": (
                14186016,
                "dec964ab1ee36cc9b0ae247d13b376627992fc57dec0454354017ab8fd84f1ea",
            ),
            "onnxruntime_providers_shared.dll": (
                22088,
                "a2b3a50956aa75a9879c8472bc7df4f7a8072bcd2db19a1b7d988e7688f293ef",
            ),
        },
    ),
    "x86": (
        f"sherpa-onnx-{VERSION}-win-x86-shared.tar.bz2",
        17780007,
        {
            "sherpa-onnx-c-api.dll": (
                3453440,
                "7f68ad643dfdcba97d84d0ce41be8128bdce4864531d9288703c76f1ab73de60",
            ),
            "onnxruntime.dll": (
                12459520,
                "ef89d273bafd7deef15abeefd16edf65beae3c76a17ff284c60627bee0a26674",
            ),
            "onnxruntime_providers_shared.dll": (
                10240,
                "56cc9ebd9416a549082521c004ba8f0f0f24d7c65bf3e09094eb70860987ea19",
            ),
        },
    ),
}


def sha256_of(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def opener(use_proxy):
    if use_proxy:
        return urllib.request.build_opener(
            urllib.request.ProxyHandler({"http": PROXY, "https": PROXY})
        )
    return urllib.request.build_opener(urllib.request.ProxyHandler({}))


def download(arch, use_proxy=True):
    name, size, files = ARCHS[arch]
    url = f"https://github.com/k2-fsa/sherpa-onnx/releases/download/{VERSION}/{name}"
    dest = os.path.join(ROOT, "cache", name)
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    if os.path.isfile(dest) and os.path.getsize(dest) == size:
        print(f"  {name} 已存在，跳过下载")
        return dest
    tmp = dest + ".part"
    print(f"  {name} <- {url}")
    req = urllib.request.Request(url, headers={"User-Agent": "feihe-fetch/1"})
    with opener(use_proxy).open(req, timeout=120) as r, open(tmp, "wb") as f:
        total = int(r.headers.get("Content-Length") or 0)
        done = 0
        while True:
            chunk = r.read(1 << 20)
            if not chunk:
                break
            f.write(chunk)
            done += len(chunk)
            if total:
                print(
                    f"\r    {done/1048576:6.1f} / {total/1048576:6.1f} MB  {done*100//total:3d}%",
                    end="",
                    flush=True,
                )
        print()
    if os.path.getsize(tmp) != size:
        print(f"  [!] 大小不符：{os.path.getsize(tmp)} != {size}")
        os.remove(tmp)
        sys.exit(1)
    os.replace(tmp, dest)
    return dest


def extract(arch, tar_path):
    name, _size, files = ARCHS[arch]
    outdir = os.path.join(OUT, arch)
    os.makedirs(outdir, exist_ok=True)
    want = set(files) or {
        "sherpa-onnx-c-api.dll",
        "onnxruntime.dll",
        "onnxruntime_providers_shared.dll",
    }
    # tar 里 bin/ 和 lib/ 各放一份同名 DLL，按名字去重后取最后一份
    seen = {}
    with tarfile.open(tar_path, "r:bz2") as tf:
        for m in tf.getmembers():
            base = os.path.basename(m.name)
            if base in want and m.isfile():
                with tf.extractfile(m) as src:
                    seen[base] = src.read()
    for base, data in seen.items():
        with open(os.path.join(outdir, base), "wb") as f:
            f.write(data)
    got = len(seen)
    print(f"  {arch}: 解出 {got} 个 DLL -> {outdir}")
    if got != len(want):
        print(f"  [!] 期望 {len(want)} 个，实得 {got} 个")
        sys.exit(1)


def verify():
    ok = True
    for arch, (_name, _size, files) in ARCHS.items():
        outdir = os.path.join(OUT, arch)
        for fn, (want_size, want_sha) in files.items():
            p = os.path.join(outdir, fn)
            if not os.path.isfile(p):
                print(f"缺失 {arch}/{fn}")
                ok = False
                continue
            got = sha256_of(p)
            actual = os.path.getsize(p)
            if actual != want_size or got != want_sha:
                print(f"不匹配 {arch}/{fn}: size={actual} sha={got}")
                ok = False
    if ok:
        print("OK：sherpa-onnx Windows 运行时齐全且校验通过")
        return 0
    return 1


def copy_from(arch, src_dir):
    """从本地已解包目录拷（离线）——只按文件名找。"""
    outdir = os.path.join(OUT, arch)
    os.makedirs(outdir, exist_ok=True)
    names = set(ARCHS[arch][2]) or {
        "sherpa-onnx-c-api.dll",
        "onnxruntime.dll",
        "onnxruntime_providers_shared.dll",
    }
    found = {}
    for root, _dirs, files in os.walk(src_dir):
        for n in names:
            if n in files:
                found.setdefault(n, os.path.join(root, n))
    for n in names:
        if n in found:
            with open(found[n], "rb") as f:
                data = f.read()
            with open(os.path.join(outdir, n), "wb") as f:
                f.write(data)
            print(f"  {arch}: {n} ({len(data)} B, sha={sha256_of(os.path.join(outdir, n))[:16]}…)")
        else:
            print(f"  {arch}: 找不到 {n}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--verify", action="store_true")
    ap.add_argument("--from", dest="src", default=None)
    ap.add_argument("--arch", choices=["x64", "x86"], default=None)
    ap.add_argument("--no-proxy", action="store_true")
    a = ap.parse_args()
    if a.verify:
        sys.exit(verify())
    archs = [a.arch] if a.arch else ["x64", "x86"]
    if a.src:
        for arch in archs:
            copy_from(arch, a.src)
    else:
        for arch in archs:
            tar_path = download(arch, use_proxy=not a.no_proxy)
            extract(arch, tar_path)
    print("提示：首次跑后可用 --verify 确认哈希；x86 的 EXPECTED 表需要在首拉后补上。")


if __name__ == "__main__":
    main()
