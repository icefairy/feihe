#!/usr/bin/env python3
"""从外部词源里挑词，写成 `tools/wordlists/*.txt`（供 gen_extra.py 生成词库）。

源数据由 `tools/fetch_expand.py` 抓到 `cache/expand/`：

  THUOCL_*.txt        清华开放中文词库，词 + 真实语料频次（IT/财经/医学/饮食/汽车/法律/
                      成语/地名/历史名人/诗词/动物）——按频次截断，取「常用」那一截。
  ext.dict.yaml       rime-ice 扩展词库（带注音），只取三个字的词补进 common。
  idiom.json         新华字典库成语 30895 条（带拼音），拼音同时写成 override，
                     因为成语里多音字多（一叶扁舟 / 大腹便便），pypinyin 会翻车。
  xiehouyu.json      新华字典库歇后语 14032 条，只收**引子**（「周瑜打黄盖」那段），
                     后语不收：没人按「一个愿打一个愿挨」整句打字。

去重：脚本自身按「已有词库 + 本次已选」去重；`gen_extra.py` 还会按分类顺序再兜一层，
`build.rs` 最后按「词+拼音」再兜一层——三道都不会让同一个词进两份。

用法：
    python tools/pick_words.py            # 只报告，不写文件
    python tools/pick_words.py --write    # 写 tools/wordlists/*.txt
"""
import glob
import json
import os
import re
import sys
from collections import defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXP = os.path.join(ROOT, "cache", "expand")
WL = os.path.join(ROOT, "tools", "wordlists")

CJK_ONLY = re.compile(r"^[\u4e00-\u9fff]+$")

# THUOCL 分文件 → (目标分类前缀, 最少字数, 最多字数, 最多取多少条)
THUOCL_CAP = {
    "IT": ("it_50", 2, 6, 999999),
    "medical": ("medical", 2, 6, 8000),
    "caijing": ("finance", 2, 6, 3000),
    "law": ("law", 2, 6, 3000),
    "food": ("food", 2, 5, 2000),
    "car": ("car", 2, 5, 1200),
    "animal": ("animal", 2, 5, 2500),
    "diming": ("place_10", 2, 5, 2500),
    "lishimingren": ("person", 2, 4, 1500),
    # 诗词、成语单独处理
}

# 歇后语引子里这些字开头/结尾基本没法单独成词，去掉
BAD_EDGE = "的了是在个不有个和就都很也还又才"


def read_text_lines(path):
    """读 THUOCL（有的是 utf-8 BOM + CRLF，个别带 gbk 片段）。"""
    raw = open(path, "rb").read()
    for enc in ("utf-8-sig", "gbk", "utf-8"):
        try:
            return raw.decode(enc).splitlines()
        except UnicodeDecodeError:
            continue
    return raw.decode("utf-8", "replace").splitlines()


def load_known():
    known = set()
    for base in ("src/dict.txt", "src/extra_dict.txt", "src/user_dict.txt"):
        p = os.path.join(ROOT, base)
        if not os.path.exists(p):
            continue
        for line in open(p, encoding="utf-8"):
            if "\t" in line:
                known.add(line.split("\t", 1)[0].strip())
    return known


def load_chars():
    chars = set()
    for line in open(os.path.join(ROOT, "src", "dict.txt"), encoding="utf-8"):
        if "\t" in line:
            w = line.split("\t", 1)[0]
            if len(w) == 1:
                chars.add(w)
    return chars


def tuocha_candidates(name, lo, hi, cap, known, chars):
    path = os.path.join(EXP, "THUOCL_%s.txt" % name)
    if not os.path.exists(path):
        return []
    rows = []
    for line in read_text_lines(path):
        parts = line.replace("\u3000", " ").split()
        if len(parts) < 2:
            continue
        w = parts[0].strip()
        try:
            f = int(parts[1])
        except ValueError:
            continue
        if not CJK_ONLY.match(w) or not (lo <= len(w) <= hi):
            continue
        if w in known or not all(c in chars for c in w):
            continue
        rows.append((f, w))
    rows.sort(key=lambda t: -t[0])
    seen, out = set(), []
    for f, w in rows:
        if w in seen:
            continue
        seen.add(w)
        out.append(w)
        if len(out) >= cap:
            break
    return out


VALID_SYL = set()


def load_syllables():
    """合法音节表：从 `src/dict.txt` 的拼音列里收集（人核对过，就是编码的依据）。"""
    for line in open(os.path.join(ROOT, "src", "dict.txt"), encoding="utf-8"):
        if "	" not in line:
            continue
        for tok in line.rstrip().split("	", 1)[1].split():
            VALID_SYL.add(tok)


def strip_tone(py):
    """idiom.json 的拼音带声调（ā bí dì yù）→ 无声调音节（a bi di yu）。

    新华字典库有个别条目的拼音是错的、不是普通话音节（`昂昂自若` 写成
    `ang ang zi roo`、`枝干相持` 写成 `zhi gan xiang xhi`）。这样的 override 会让词
    「编码失败」——词等于不存在。所以只要有一个音节不在 `src/dict.txt` 的音节表里，
    整条 override 就丢掉，让 gen_extra 退回 pypinyin 去算（那几个字 pypinyin 是对的）。
    """
    import unicodedata

    out = []
    for syl in py.split():
        s = unicodedata.normalize("NFD", syl.lower())
        s = "".join(c for c in s if unicodedata.category(c) != "Mn")
        s = s.replace("ü", "v")
        s = re.sub(r"[^a-z]", "", s)
        if not s or (VALID_SYL and s not in VALID_SYL):
            return ""
        out.append(s)
    return " ".join(out)


def idiom_candidates(known, chars):
    """成语：THUOCL 的频率榜在前（那是语料统计出来的「常用」），再补新华字典库。

    返回 (词表, overrides)。
    """
    order, freq_words = [], set()
    path = os.path.join(EXP, "THUOCL_chengyu.txt")
    if os.path.exists(path):
        rows = []
        for line in read_text_lines(path):
            parts = line.replace("\u3000", " ").split()
            if len(parts) < 2:
                continue
            try:
                rows.append((int(parts[1]), parts[0].strip()))
            except ValueError:
                continue
        rows.sort(key=lambda t: -t[0])
        for _, w in rows:
            if (CJK_ONLY.match(w) and 3 <= len(w) <= 8 and w not in known
                    and all(c in chars for c in w)):
                order.append(w)
                freq_words.add(w)
    seen = set(order)
    ov = {}
    p = os.path.join(EXP, "idiom.json")
    if os.path.exists(p):
        for it in json.load(open(p, encoding="utf-8")):
            w = (it.get("word") or "").strip()
            if not CJK_ONLY.match(w) or not (3 <= len(w) <= 8):
                continue
            if w in known or w in seen or not all(c in chars for c in w):
                continue
            seen.add(w)
            order.append(w)
            py = strip_tone(it.get("pinyin") or "")
            if py and len(py.split()) == len(w):
                ov[w] = py
    # 语料里真有频次的才是「常用四字成语」，其余（长尾）排后面
    order.sort(key=lambda w: (w not in freq_words, len(w)))
    return order, ov


def xiehouyu_candidates(known, chars):
    p = os.path.join(EXP, "xiehouyu.json")
    if not os.path.exists(p):
        return []
    out, seen = [], set()
    for it in json.load(open(p, encoding="utf-8")):
        w = (it.get("riddle") or "").strip()
        w = re.sub(r"[，。、！？“”‘’；：\s]", "", w)
        if not CJK_ONLY.match(w) or not (3 <= len(w) <= 8):
            continue
        if w[0] in BAD_EDGE or w[-1] in BAD_EDGE:
            continue
        if w in known or w in seen or not all(c in chars for c in w):
            continue
        seen.add(w)
        out.append(w)
    out.sort(key=lambda w: (len(w), w))
    return out


def ext_three_char(known, chars):
    """rime-ice 扩展词库里缺的三个字词（按词典自身权重降序 = 常见的在前）。"""
    out, seen = [], set()
    started = False
    for line in open(os.path.join(EXP, "ext.dict.yaml"), encoding="utf-8"):
        if line.startswith("..."):
            started = True
            continue
        if not started or "\t" not in line:
            continue
        w = line.split("\t", 1)[0].strip()
        if len(w) != 3 or not CJK_ONLY.match(w):
            continue
        if w in known or w in seen or not all(c in chars for c in w):
            continue
        seen.add(w)
        out.append(w)
    return out


def hot_words(known, chars):
    """近年网络/科技热词，手工整理（tools/wordlists/hot.txt 也可手改）。"""
    p = os.path.join(WL, "hot.txt")
    if not os.path.exists(p):
        return []
    out = []
    for line in open(p, encoding="utf-8"):
        w = line.strip()
        if not w or w.startswith("#"):
            continue
        if CJK_ONLY.match(w) and 2 <= len(w) <= 8 and w not in known and all(c in chars for c in w):
            out.append(w)
    return out


def write_frag(prefix, words):
    path = os.path.join(WL, prefix + ".txt")
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("# 由 tools/pick_words.py 从外部词源挑出的候选词（一行一个，拼音由 gen_extra.py 现算）\n")
        for w in words:
            f.write(w + "\n")
    return path


def main():
    write = "--write" in sys.argv
    load_syllables()
    known = load_known()
    chars = load_chars()
    print("已有词 %d 条，单字 %d 个" % (len(known), len(chars)))

    plan = {}
    for name, (prefix, lo, hi, cap) in THUOCL_CAP.items():
        ws = tuocha_candidates(name, lo, hi, cap, known, chars)
        plan[prefix] = ws
        print("THUOCL %-14s → %-10s %6d 条" % (name, prefix, len(ws)))

    idio, idio_ov = idiom_candidates(known, chars)
    plan["idiom"] = idio
    print("成语          → %-10s %6d 条" % ("idiom", len(idio)))

    xhy = xiehouyu_candidates(known, chars)
    plan["xiehouyu"] = xhy
    print("歇后语(引子)  → %-10s %6d 条" % ("xiehouyu", len(xhy)))

    three = ext_three_char(known, chars)
    plan["common_50"] = three
    print("扩展词库三字  → %-10s %6d 条" % ("common_50", len(three)))

    hot = hot_words(known, chars)
    print("热词          → %-10s %6d 条" % ("hot", len(hot)))

    total = sum(len(v) for v in plan.values()) + len(hot)
    print("合计新增候选 %d 条" % total)
    if not write:
        print("（只报告，未写文件；加 --write 落盘）")
        return
    for prefix, ws in plan.items():
        print("写出", write_frag(prefix, ws))
    if hot:
        print("写出", write_frag("hot_20", hot))
    ov_path = os.path.join(WL, "_overrides_idiom.txt")
    with open(ov_path, "w", encoding="utf-8", newline="\n") as f:
        f.write("# 成语拼音（来源：chinese-xinhua idiom.json），由 tools/pick_words.py 生成\n")
        for w, py in sorted(idio_ov.items()):
            f.write("%s\t%s\n" % (w, py))
    print("写出", ov_path, len(idio_ov), "条拼音")


if __name__ == "__main__":
    main()
