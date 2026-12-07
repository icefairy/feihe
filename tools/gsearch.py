#!/usr/bin/env python3
"""Gitee 仓库搜索（走本地代理）。

用法: python tools/gsearch.py "影子输入法" [--limit 10]
环境: 代理默认 http://127.0.0.1:10808，可用 GH_PROXY 覆盖。
"""
import json
import os
import sys
import urllib.parse
import urllib.request

PROXY = os.environ.get("GH_PROXY", "http://127.0.0.1:10808")


def main() -> None:
    args = sys.argv[1:]
    limit = 10
    if "--limit" in args:
        i = args.index("--limit")
        limit = int(args[i + 1])
        del args[i:i + 2]
    if not args:
        print(__doc__)
        return
    q = " ".join(args)
    url = "https://gitee.com/api/v5/search/repositories?" + urllib.parse.urlencode({"q": q, "per_page": limit})
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    op = urllib.request.build_opener(urllib.request.ProxyHandler({"http": PROXY, "https": PROXY}))
    with op.open(req, timeout=40) as r:
        d = json.loads(r.read().decode("utf-8", "replace"))
    print(f"[gitee] {q}  ({len(d)} 条)")
    for r in d:
        print(f"{r.get('full_name'):<40} ★{r.get('stargazers_count', 0):<6} {(r.get('description') or '')[:90]}")


if __name__ == "__main__":
    main()
