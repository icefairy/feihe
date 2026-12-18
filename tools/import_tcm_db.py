#!/usr/bin/env python3
"""从中医宝典 tcm.db 提取 中药/中成药/方剂/穴位 名字 → 飞鹤词库 wordlists 源文件。

用法：python tools/import_tcm_db.py [--db /data/store/tcm/tcm.db]

输出：
  tools/wordlists/tcm_herb_db.txt      中药名（源 db cat=herb）
  tools/wordlists/tcm_patent_db.txt    中成药名（cat=patent）
  tools/wordlists/tcm_formula_db.txt   方剂名（cat=formula，去掉书名号与出处括号）
  tools/wordlists/tcm_acupoint_db.txt  穴位名（cat=acupoint + dong，经络穴+董氏奇穴）
  tools/wordlists/_overrides_tcm_db.txt   db 自带拼音转无声调（ü→v）钉死读音

拼音来源：herb/patent/dong 的 py 字段带声调（如 Bù Diāo Mù），转无声调后
比 pypinyin 猜的生僻字读音可靠；acupoint 的 py 是穴位代码（BL22）不能用，
formula 无 py —— 这两类交给 gen_extra.py 的 pypinyin + dict.txt 校验流程。
"""

import argparse
import os
import re
import sqlite3

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WL = os.path.join(ROOT, "tools", "wordlists")
DEFAULT_DB = "/data/store/tcm/tcm.db"

# 带声调拉丁字母 → 无声调（含 ü→v，符合飞鹤 nv/lv/lve 写法）。
# ★注意 db 拼音里混用了 IPA 字符 ɑ(U+0251)/ɡ(U+0261) 而非 ASCII a/g，
#   不映射会被后面的 [^a-z\s] 正则删掉：zhɑnɡ→zhng、xiōnɡ→xion（词就打不出来了）。
TONE_MAP = str.maketrans(
    "āáǎàēéěèīíǐìōóǒòūúǔùǖǘǚǜüɑɡ",
    "aaaaeeeeiiiioooouuuuvvvvvag",
)


def strip_tone(py: str) -> str:
    """'Bù Diāo Mù' → 'bu diao mu'；'ǚ'/'ü' → 'v'；'ɑ/ɡ' → 'a/g'。"""
    s = py.strip().translate(TONE_MAP).lower()
    s = re.sub(r"[^a-z\s]", "", s)
    return " ".join(s.split())


def load_char_readings():
    """单字 → 词库里登记过的读音（dict.txt 是人核对过的编码依据）。"""
    readings = {}
    path = os.path.join(ROOT, "src", "dict.txt")
    with open(path, encoding="utf-8") as f:
        for line in f:
            if "\t" not in line:
                continue
            w, py = line.rstrip("\n").split("\t", 1)
            if len(w) == 1:
                readings.setdefault(w, []).append(py.strip())
    return readings


def correct_by_dict(py: str, name: str, readings: dict) -> str:
    """db 拼音逐字用 dict.txt 校验：单字只有唯一读音而 db 给的不一样 → 以 dict.txt 为准。

    db 自带拼音多数比 pypinyin 可靠（生僻字），但少数明显错（射干 Yè Gān 实为
    shè gān、陈仓米 Chén Shēnɡ Mǐ 实为 cén cāng mǐ）。单字唯一读音时纠正，
    多音字保留 db 判断（db 的词级判断通常比 pypinyin 准）。
    """
    toks = py.split()
    if len(toks) != len(name):
        return py
    fixed = []
    for ch, t in zip(name, toks):
        rd = readings.get(ch)
        if rd and t not in rd and len(rd) == 1:
            fixed.append(rd[0])
        else:
            fixed.append(t)
    return " ".join(fixed)


# db 的 py 字段偶尔把词根和剂型连在一起写（`Naodesheng W a n` → `nao w sheng wan`、
# `yinianjin`），出来的「音节」不是合法拼音。飞鹤按空格拆音节，一个音节编不出码
# 整条词就编不出码——词等于不存在，而 core 的 `generated_words_are_all_searchable`
# 正是钉这件事的（2026-12-18 CI 第一次跑就被它红着，1469 条）。
# 判定用 ASCII 音节表，不引第三方拼音库：音节 ≤6 字母、全小写、首字母是声母表里的。
SYL = re.compile(r"^[bpmfdtnlgkhjqxrzcsyw](?:[uioaeüvng]{0,5})$")


def syllables_ok(py: str, name: str, readings: dict) -> bool:
    """db 拼音能不能被飞鹤编码：空格分词后每个音节都得是合法拼音。

    只在音节数 == 字数时才顺带做逐字校验（多音字不拦，词级判断通常比单字准，
    这一点和 `correct_by_dict` 的取舍一致）。
    """
    toks = py.split()
    if not toks or not all(SYL.match(t) for t in toks):
        return False
    if len(toks) != len(name):
        return True
    return all(ch not in readings or t in readings[ch] for ch, t in zip(name, toks))


def clean_formula(name: str) -> str:
    """方剂名去书名号与出处括号：'《金匮》六味地黄丸（景岳全书）' → '六味地黄丸'。"""
    s = re.sub(r"《[^》]*》", "", name)
    s = re.sub(r"（[^）]*）", "", s)
    return s.strip()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DEFAULT_DB)
    args = ap.parse_args()
    con = sqlite3.connect(args.db)

    def names(cat_key, min_blen=0):
        sql = "select name, py from item where cat=(select id from cat where key=?)"
        if min_blen:
            sql += " and blen>=?"
            return con.execute(sql, (cat_key, min_blen)).fetchall()
        return con.execute(sql, (cat_key,)).fetchall()

    # 中药：tcm.db 的 11299 味是「大家中医」全库（按拼音每 200 味一组，含大量
    # 冷僻别名/地方药/食材，如「八哥」「白酒」「白马阴茎」），不是常用药。
    # 正文长度 blen 是可靠分层信号：常用药有《神农本草经》等大段论述（麻黄 4510、
    # 人参 4891），冷僻药中位仅 175 字。取 blen>=500 的约 552 味 + 原人工常用表
    # 504 味（tools/wordlists/tcm_herb*.txt）合并去重 → 约 700-800 味常用药。
    herb_common = set()
    import glob as _glob
    for p in _glob.glob(os.path.join(WL, "tcm_herb*.txt")):
        for line in open(p, encoding="utf-8"):
            w = line.strip().split("\t")[0] if line.strip() and not line.startswith("#") else ""
            if w:
                herb_common.add(w)
    herb_db = names("herb", min_blen=500)
    herb_db_names = {n for n, _ in herb_db}
    # 人工常用表里 db 没有的也带上（如「生地黄」「天冬」，db 全库无此名）
    herb_extra = [(w, "") for w in sorted(herb_common - herb_db_names)]

    groups = {
        "tcm_herb_db": herb_db + herb_extra,
        "tcm_patent_db": names("patent"),  # 中成药 1480：有限集，全量
        # 方剂：清洗后去重（原名带出处各占一条，清洗后大量重名）
        "tcm_formula_db": [(clean_formula(n), "") for n, _ in names("formula")],
        # 穴位：经络腧穴 + 董氏奇穴；acupoint 的 py 是代码、dong 部分带声调拼音
        "tcm_acupoint_db": names("acupoint") + names("dong"),
    }

    overrides = {}
    skipped = []
    readings = load_char_readings()
    for cat, items in groups.items():
        seen = set()
        with_py = 0
        out = []
        for name, py in items:
            if not name or name in seen:
                continue
            seen.add(name)
            out.append(name)
            if py and not re.match(r"^[A-Z]{1,2}\d+$", py.strip()):
                plain = strip_tone(py)
                if plain:
                    plain = correct_by_dict(plain, name, readings)
                    if not syllables_ok(plain, name, readings):
                        # 编不出码就别钉进读音表：宁可让 gen_extra.py 用 pypinyin 现算，
                        # 也不要一个「词编不出码」的读音进词库。
                        skipped.append((name, plain))
                        continue
                    overrides[name] = plain
                    with_py += 1
        path = os.path.join(WL, f"dajia_{cat}.txt")
        with open(path, "w", encoding="utf-8", newline="\n") as f:
            f.write("# 从 /data/store/tcm/tcm.db 提取（中医宝典），由 tools/import_tcm_db.py 生成\n")
            for w in out:
                f.write(w + "\n")
        print(f"{cat:18} {len(out):6} 词（其中 {with_py} 条带 db 拼音）→ tools/wordlists/{cat}.txt")

    # 被跳过的词单独留一份清单：它们没被钉死读音，改由 gen_extra.py 用 pypinyin 现算。
    rv = os.path.join(WL, "_review_tcm_db.txt")
    with open(rv, "w", encoding="utf-8", newline="\n") as f:
        f.write("# db 自带拼音过不了「可编码」校验、被 import_tcm_db.py 跳过的词"
                "（由 tools/import_tcm_db.py 生成）。\n")
        f.write("# 这些词没有钉死读音，改由 tools/gen_extra.py 用 pypinyin 现算；\n"
                "# 要收就复核拼音后钉进 tools/pinyin_overrides.txt。\n")
        for w, py in sorted(skipped):
            f.write(f"{w}\t{py}\n")
    print(f"拼音不可编码、已跳过: {len(skipped)} 条 → tools/wordlists/_review_tcm_db.txt")

    ov_path = os.path.join(WL, "_overrides_tcm_db.txt")
    with open(ov_path, "w", encoding="utf-8", newline="\n") as f:
        f.write("# 中医宝典 db 自带拼音（去声调，ü→v），由 tools/import_tcm_db.py 生成\n")
        for w in sorted(overrides):
            f.write(f"{w}\t{overrides[w]}\n")
    print(f"读音钉死: {len(overrides)} 条 → tools/wordlists/_overrides_tcm_db.txt")


if __name__ == "__main__":
    main()
