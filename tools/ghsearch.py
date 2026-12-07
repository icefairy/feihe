#!/usr/bin/env python3
"""GitHub 仓库搜索（走本地代理，UTF-8 查询）。

用法:
  python tools/ghsearch.py "查询词" [--limit 8]
  python tools/ghsearch.py --code "repo:rime/librime sentence"   # 代码搜索(需 token, 可选)
环境: 代理默认 http://127.0.0.1:10808，可用 GH_PROXY 覆盖。
"""
import json
import os
import sys
import urllib.parse
import urllib.request

PROXY = os.environ.get("GH_PROXY", "http://127.0.0.1:10808")


def get(url: str) -> dict:
    req = urllib.request.Request(url, headers={
        "User-Agent": "mizar-ghsearch",
        "Accept": "application/vnd.github+json",
    })
    opener = urllib.request.build_opener(
        urllib.request.ProxyHandler({"http": PROXY, "https": PROXY})
    )
    with opener.open(req, timeout=40) as r:
        return json.loads(r.read().decode("utf-8"))


def main() -> None:
    args = [a for a in sys.argv[1:]]
    if not args:
        print(__doc__)
        return
    limit = 8
    if "--limit" in args:
        i = args.index("--limit")
        limit = int(args[i + 1])
        del args[i:i + 2]
    q = " ".join(args)
    url = "https://api.github.com/search/repositories?" + urllib.parse.urlencode({
        "q": q, "per_page": min(limit, 30), "sort": "stars",
    })
    d = get(url)
    print("total:", d.get("total_count"))
    for r in d.get("items", []):
        print(f"{r['full_name']:<45} ★{r['stargazers_count']:<7} {r['language'] or '':<10} {(r['description'] or '')[:100]}")


if __name__ == "__main__":
    main()
