# tools/imehost —— IMM32（老式 IME）兼容层的测试工具

飞鹤 PC 版平时走 TSF（`src/textservice.rs`）；`src/ime.rs` 是给只认 IMM32 的老程序
（IE 之类）用的兼容层。这个目录是两个不带依赖的 C 小工具，用来验证它。

## 1. `ime_direct_test.c` —— 协议级自检（不需要注册，也不需要管理员）

造一个真的 EDIT 控件窗口 → `ImmGetContext` 拿 HIMC → 直接调导出的
`ImeInquire` / `ImeSelect` / `ImeProcessKey` / `ImeToAsciiEx`，把 `TRANSMSGLIST`
里该发的 `WM_IME_*` 消息、`ImmGetCompositionStringW` 读到的组合串 / 结果串、
`ImmGetCandidateListW` 读到的候选表都打印出来。

```bash
export PATH="/c/llvm-mingw/llvm-mingw-20260908-ucrt-x86_64/bin:$PATH"
x86_64-w64-mingw32-clang -O2 -o ime_direct_test.exe ime_direct_test.c -limm32 -luser32
./ime_direct_test.exe '<path to feihe.dll>'
```

期望（节选）：敲 `n i h a o` 再空格，`GCS_RESULTSTR` 是「你好」（`4f60 597d`）；
`d e 1` 得到「的」；退格 / Esc 的 `GCS_COMPSTR` 归零。

> 注意：这个工具用 `ImmGetContext` 的 HIMC —— `ImmCreateContext()` 造出来的
> standalone 上下文在 Windows 上 `ImmLockIMC` 会返回 NULL，IME 写不了 IMC。

## 2. `imehost.c` —— 系统级宿主（要先用 `installer/install_ime.ps1` 注册）

一个经典 Win32 EDIT 窗口（不走 TSF），把线程键盘布局切到 KLID `E0F10804`，
往 EDIT 投递字母 + 空格，再把 EDIT 里的文本写到输出文件。

```bash
x86_64-w64-mingw32-clang -O2 -o imehost.exe imehost.c -limm32 -luser32 -lgdi32
./imehost.exe out.txt E0F10804 nihao     # out.txt 里 text=你好 即通过
```

## 3. `probe_inquire.c` —— 直接 LoadLibrary 探针

确认 DLL 能加载、`ImeInquire` 能返回类名 / IMEINFO：

```bash
x86_64-w64-mingw32-clang -O2 -o probe_inquire.exe probe_inquire.c
./probe_inquire.exe
```

## 注册（安装脚本）

`installer/install_ime.ps1`（需管理员）：

- 把 64 位 `feihe.dll` 拷成 `%WINDIR%\System32\feihe_ime.dll`，
  32 位拷成 `%WINDIR%\SysWOW64\feihe_ime.dll`（同名，WOW64 重定向按位数各取各的）；
- 写 `HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\E0F10804`：
  `Layout Text` / `Layout File=KBDUS.DLL` / `IME File=feihe_ime.dll`；
- `input.dll!InstallLayoutOrTip("0804:E0F10804", 0)` 加进当前用户输入法列表
  （**要带 `0804:` 前缀**，光写 KLID 会返回 FALSE）。
