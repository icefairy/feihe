#!/usr/bin/env python3
"""极简网页搜索（Bing HTML / DuckDuckGo Html），走本地代理。

用法:
  python tools/websearch.py "影子输入法 github"
  python tools/websearch.py "rime sentence segmentation" --engine ddg
环境: 代理默认 http://127.0.0.1:10808，可用 GH_PROXY 覆盖。输出: 标题 / 链接 / 摘要。
"""
import html
import os
import re
import sys
import urllib.parse
import urllib.request

PROXY = os.environ.get("GH_PROXY", "http://127.0.0.1:10808")
UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/124.0 Safari/537.36"


def fetch(url: str) -> str:
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": PROXY, "https": PROXY}))
    with opener.open(req, timeout=40) as r:
        raw = r.read()
    for enc in ("utf-8", "gbk"):
        try:
            return raw.decode(enc)
        except UnicodeDecodeError:
            continue
    return raw.decode("utf-8", "replace")


def strip(t: str) -> str:
    t = re.sub(r"<[^>]+>", "", t)
    return html.unescape(re.sub(r"\s+", " ", t)).strip()


def bing(q: str, n: int = 8):
    page = fetch("https://www.bing.com/search?" + urllib.parse.urlencode({"q": q, "setlang": "zh-hans"}))
    out = []
    for m in re.finditer(r'<li class="b_algo".*?</li>', page, re.S):
        blk = m.group(0)
        a = re.search(r'<h2><a[^>]*href="([^"]+)"[^>]*>(.*?)</a>', blk, re.S)
        if not a:
            continue
        snip = re.search(r'<p[^>]*>(.*?)</p>', blk, re.S)
        out.append((strip(a.group(2)), a.group(1), strip(snip.group(1)) if snip else ""))
        if len(out) >= n:
            break
    return out


def ddg(q: str, n: int = 8):
    page = fetch("https://html.duckduckgo.com/html/?" + urllib.parse.urlencode({"q": q}))
    out = []
    for m in re.finditer(r'<a rel="nofollow" class="result__a" href="([^"]+)">(.*?)</a>.*?<a class="result__snippet"[^>]*>(.*?)</a>', page, re.S):
        url = html.unescape(m.group(1))
        if "uddg=" in url:
            url = urllib.parse.unquote(re.search(r"uddg=([^&]+)", url).group(1))
        out.append((strip(m.group(2)), url, strip(m.group(3))))
        if len(out) >= n:
            break
    return out


def main() -> None:
    args = sys.argv[1:]
    engine = "bing"
    if "--engine" in args:
        i = args.index("--engine")
        engine = args[i + 1]
        del args[i:i + 2]
    if not args:
        print(__doc__)
        return
    q = " ".join(args)
    rows = bing(q) if engine == "bing" else ddg(q)
    print(f"[{engine}] {q}  ({len(rows)} 条)")
    for i, (t, u, s) in enumerate(rows, 1):
        print(f"{i}. {t}\n   {u}\n   {s[:220]}")


if __name__ == "__main__":
    main()
