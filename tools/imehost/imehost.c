// 飞鹤输入法 · IMM32 兼容层的最小测试宿主
//
// 目的：一个**经典 Win32 EDIT 控件**（不经 TSF，走 imm32），
// 把线程键盘布局切到 IMM32 兼容层（默认 KLID E0F10804），
// 往 EDIT 投递一串字母 + 空格，再把 EDIT 的文本读出来。
//
// 编译（llvm-mingw）:
//   x86_64-w64-mingw32-clang -O2 -o imehost.exe imehost.c -limm32 -luser32 -lgdi32
// 用:
//   imehost.exe <输出文件> <KLID> <要敲的字母...>
// 例:
//   imehost.exe out.txt E0F10804 nihao
//
// 判据：out.txt 里是「你好」= IMM32 通道通了。

#include <windows.h>
#include <imm.h>
#include <stdio.h>
#include <string.h>

static HWND g_edit;

static LRESULT CALLBACK WndProc(HWND h, UINT m, WPARAM w, LPARAM l) {
    return DefWindowProcW(h, m, w, l);
}

static void pump(DWORD ms) {
    DWORD end = GetTickCount() + ms;
    MSG msg;
    while (GetTickCount() < end) {
        while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Sleep(5);
    }
}

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: imehost.exe <outfile> <KLID> <letters...>\n");
        return 2;
    }
    const char *outfile = argv[1];
    const char *klid = argv[2];

    SetConsoleOutputCP(65001);

    WNDCLASSW wc;
    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = WndProc;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"FeiheImeHostWnd";
    RegisterClassW(&wc);

    HWND hwnd = CreateWindowExW(0, wc.lpszClassName, L"imehost", WS_OVERLAPPEDWINDOW,
                                CW_USEDEFAULT, CW_USEDEFAULT, 640, 320,
                                NULL, NULL, wc.hInstance, NULL);
    g_edit = CreateWindowExW(0, L"EDIT", L"",
                             WS_CHILD | WS_VISIBLE | WS_VSCROLL | ES_MULTILINE | ES_AUTOVSCROLL,
                             0, 0, 600, 240, hwnd, (HMENU)1, wc.hInstance, NULL);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    SetFocus(g_edit);
    pump(200);

    // 切到 IMM32 键盘布局
    wchar_t wklid[16];
    MultiByteToWideChar(CP_UTF8, 0, klid, -1, wklid, 16);
    HKL hkl = LoadKeyboardLayoutW(wklid, KLF_ACTIVATE);
    if (!hkl) {
        fprintf(stderr, "LoadKeyboardLayoutW(%s) failed err=%lu\n", klid, GetLastError());
    }
    ActivateKeyboardLayout(hkl, 0);
    pump(200);

    // 投递字母 + 空格
    for (int a = 3; a < argc; ++a) {
        for (const char *p = argv[a]; *p; ++p) {
            UINT vk = (UINT)(unsigned char)*p;
            if (vk >= 'a' && vk <= 'z') vk -= 32;
            PostMessageW(g_edit, WM_KEYDOWN, vk, 1);
            PostMessageW(g_edit, WM_KEYUP, vk, 0xC0000001);
            pump(60);
        }
        // 每段末尾发一个空格：选第一候选上屏
        PostMessageW(g_edit, WM_KEYDOWN, VK_SPACE, 1);
        PostMessageW(g_edit, WM_KEYUP, VK_SPACE, 0xC0000001);
        pump(100);
    }
    pump(300);

    // 读取 EDIT 文本
    int len = GetWindowTextLengthW(g_edit);
    wchar_t *buf = (wchar_t *)HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, (len + 2) * sizeof(wchar_t));
    GetWindowTextW(g_edit, buf, len + 1);
    char u8[4096];
    int nu = WideCharToMultiByte(CP_UTF8, 0, buf, -1, u8, sizeof(u8), NULL, NULL);
    (void)nu;

    FILE *f = fopen(outfile, "wb");
    if (f) {
        fprintf(f, "klid=%s\n", klid);
        fprintf(f, "hkl=%p\n", (void *)hkl);
        fprintf(f, "len=%d\n", len);
        fprintf(f, "text=%s\n", u8);
        fclose(f);
    }
    HeapFree(GetProcessHeap(), 0, buf);
    return 0;
}
