// 飞鹤 IMM32 兼容层 · 不经系统注册的「直接调用」自检
//
// 用 imm32 的 ImmCreateContext 造一个 HIMC，然后像 imm32 那样直接调
// ImeSelect / ImeProcessKey / ImeToAsciiEx，并读回 ImmGetCompositionString /
// ImmGetCandidateList 看我们写进 IMC 的数据对不对。
//
// 这验证的是「IME 的协议实现」；系统注册（KLID / System32 拷贝）是另一回事。
//
// 编译:
//   x86_64-w64-mingw32-clang -O2 -o ime_direct_test.exe ime_direct_test.c -limm32 -luser32
// 用:
//   ime_direct_test.exe <feihe.dll 的路径>

#include <windows.h>
#include <imm.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    DWORD dwPrivateDataSize, fdwProperty, fdwConversionCaps, fdwSentenceCaps,
          fdwUICaps, fdwSCSCaps, fdwSelectCaps;
} IMEINFO;

typedef struct { UINT message; WPARAM wParam; LPARAM lParam; } TRANSMSG;
typedef struct { UINT uMsgCount; TRANSMSG TransMsg[16]; } TRANSMSGLIST_T;

typedef BOOL (WINAPI *PFN_INQUIRE)(IMEINFO *, LPWSTR, DWORD);
typedef BOOL (WINAPI *PFN_SELECT)(HIMC, BOOL);
typedef BOOL (WINAPI *PFN_ACTIVATE)(HIMC, BOOL);
typedef BOOL (WINAPI *PFN_PROCESSKEY)(HIMC, UINT, LPARAM, const BYTE *);
typedef UINT (WINAPI *PFN_TOASCII)(UINT, UINT, const BYTE *, TRANSMSGLIST_T *, UINT, HIMC);
typedef BOOL (WINAPI *PFN_DESTROY)(UINT);
typedef BOOL (WINAPI *PFN_SETCOMP)(HIMC, DWORD, const void *, DWORD, const void *, DWORD);
typedef BOOL (WINAPI *PFN_NOTIFY)(HIMC, DWORD, DWORD, DWORD);

static HMODULE g_mod;
static PFN_SELECT pSelect;
static PFN_PROCESSKEY pProcessKey;
static PFN_TOASCII pToAscii;

static const char *msg_name(UINT m) {
    switch (m) {
    case WM_IME_STARTCOMPOSITION: return "WM_IME_STARTCOMPOSITION";
    case WM_IME_COMPOSITION: return "WM_IME_COMPOSITION";
    case WM_IME_ENDCOMPOSITION: return "WM_IME_ENDCOMPOSITION";
    case WM_IME_NOTIFY: return "WM_IME_NOTIFY";
    default: return "?";
    }
}

static void dump_msgs(TRANSMSGLIST_T *t) {
    for (UINT i = 0; i < t->uMsgCount; i++) {
        printf("   msg[%u] %s (0x%x) w=%llx l=%llx\n", i,
               msg_name(t->TransMsg[i].message), t->TransMsg[i].message,
               (unsigned long long)t->TransMsg[i].wParam,
               (unsigned long long)t->TransMsg[i].lParam);
    }
}

static void comp_str(HIMC himc, DWORD idx, const char *label) {
    wchar_t buf[256];
    LONG n = ImmGetCompositionStringW(himc, idx, buf, (DWORD)sizeof(buf));
    if (n < 0) n = 0;
    int nn = (int)(n / 2);
    buf[nn] = 0;
    printf("   %s = [%d] ", label, (int)n);
    for (int i = 0; i < nn && i < 6; i++) printf("%04x ", (unsigned)buf[i]);
    printf("| %ls\n", buf);
}

// 模拟一次按键：先 ImeProcessKey 问，再 ImeToAsciiEx
static void key(HIMC himc, UINT vk, const char *tag) {
    BYTE ks[256] = {0};
    BOOL take = pProcessKey(himc, vk, 1, ks);
    printf("key %s vk=0x%02x ProcessKey=%d\n", tag, vk, take);
    if (!take) return;
    BYTE scan = (BYTE)MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
    TRANSMSGLIST_T t;
    memset(&t, 0, sizeof(t));
    UINT c = pToAscii(vk, scan, ks, &t, 0, himc);
    printf(" ToAsciiEx -> %u msgs\n", c);
    dump_msgs(&t);
    comp_str(himc, GCS_COMPSTR, "GCS_COMPSTR");
    comp_str(himc, GCS_RESULTSTR, "GCS_RESULTSTR");
    DWORD cnt = 0;
    ImmGetCandidateListCountW(himc, &cnt);
    printf(" candidate lists=%lu\n", cnt);
    if (cnt) {
        DWORD need = ImmGetCandidateListW(himc, 0, NULL, 0);
        if (need) {
            BYTE *b = (BYTE *)malloc(need);
            CANDIDATELIST *cl = (CANDIDATELIST *)b;
            ImmGetCandidateListW(himc, 0, cl, need);
            if (cl->dwCount) {
                wchar_t *w0 = (wchar_t *)(b + cl->dwOffset[0]);
                printf("   cand count=%lu sel=%lu pageStart=%lu pageSize=%lu first0=%04x %04x\n",
                       cl->dwCount, cl->dwSelection, cl->dwPageStart, cl->dwPageSize,
                       (unsigned)w0[0], (unsigned)w0[1]);
            } else {
                printf("   cand count=0\n");
            }
            free(b);
        }
    }
}

int main(int argc, char **argv) {
    SetConsoleOutputCP(65001);
    const char *path = argc > 1 ? argv[1] : "feihe.dll";
    wchar_t wpath[1024];
    MultiByteToWideChar(CP_UTF8, 0, path, -1, wpath, 1024);
    g_mod = LoadLibraryW(wpath);
    if (!g_mod) { printf("LoadLibrary failed err=%lu\n", GetLastError()); return 1; }

    PFN_INQUIRE pInq = (PFN_INQUIRE)GetProcAddress(g_mod, "ImeInquire");
    pSelect = (PFN_SELECT)GetProcAddress(g_mod, "ImeSelect");
    PFN_ACTIVATE pAct = (PFN_ACTIVATE)GetProcAddress(g_mod, "ImeSetActiveContext");
    pProcessKey = (PFN_PROCESSKEY)GetProcAddress(g_mod, "ImeProcessKey");
    pToAscii = (PFN_TOASCII)GetProcAddress(g_mod, "ImeToAsciiEx");
    PFN_DESTROY pDestroy = (PFN_DESTROY)GetProcAddress(g_mod, "ImeDestroy");
    PFN_NOTIFY pNotify = (PFN_NOTIFY)GetProcAddress(g_mod, "NotifyIME");
    if (!pInq || !pSelect || !pProcessKey || !pToAscii) {
        printf("missing exports\n");
        return 1;
    }

    IMEINFO info;
    wchar_t cls[256] = {0};
    BOOL r = pInq(&info, cls, 0);
    printf("ImeInquire=%d cls=%ls prop=%lx conv=%lx\n", r, cls, info.fdwProperty, info.fdwConversionCaps);
    if (!r) return 1;

    // 用真实的 EDIT 控件窗口拿 HIMC（ImmCreateContext 那种 standalone 上下文
    // 在 Windows 上 ImmLockIMC 会失败 —— 它得挂在线程的窗口上）
    WNDCLASSW wc; memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = DefWindowProcW; wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"FeiheDirectTestWnd";
    RegisterClassW(&wc);
    HWND hwnd = CreateWindowExW(0, wc.lpszClassName, L"t", WS_OVERLAPPEDWINDOW,
                                0, 0, 400, 200, NULL, NULL, wc.hInstance, NULL);
    HWND edit = CreateWindowExW(0, L"EDIT", L"", WS_CHILD | WS_VISIBLE | ES_MULTILINE,
                                0, 0, 300, 150, hwnd, NULL, wc.hInstance, NULL);
    HIMC himc = ImmGetContext(edit);
    printf("ImmGetContext(edit) -> %p\n", (void *)himc);
    if (!himc) return 1;

    printf("ImeSelect(TRUE)=%d\n", pSelect(himc, TRUE));
    printf("ImeSetActiveContext(TRUE)=%d\n", pAct(himc, TRUE));
    // 默认是不是中文态（fdwConversion 的 CMODE_NATIVE）
    DWORD conv = 0, sent = 0;
    ImmGetConversionStatus(himc, &conv, &sent);
    printf("conversion=0x%lx\n", conv);

    printf("keystate: ctrl=%d alt=%d lwin=%d rwin=%d shift=%d\n", GetKeyState(VK_CONTROL), GetKeyState(VK_MENU), GetKeyState(VK_LWIN), GetKeyState(VK_RWIN), GetKeyState(VK_SHIFT));
    // 依次敲 n i h a o 空格 -> 应该是「你好」
    key(himc, 'N', "n");
    key(himc, 'I', "i");
    key(himc, 'H', "h");
    key(himc, 'A', "a");
    key(himc, 'O', "o");
    key(himc, VK_SPACE, "space");
    // 再敲 d e 然后数字 1 选第一候选
    key(himc, 'D', "d");
    key(himc, 'E', "e");
    key(himc, '1', "1");
    // 退格 / Esc
    key(himc, 'N', "n");
    key(himc, 'I', "i");
    key(himc, VK_BACK, "bksp");
    comp_str(himc, GCS_COMPSTR, "after-bksp-compstr");
    key(himc, VK_ESCAPE, "esc");

    printf("NotifyIME(cancel)=%d\n", pNotify ? pNotify(himc, 21, 4, 0) : -1);
    pSelect(himc, FALSE);
    pDestroy(0);
    ImmDestroyContext(himc);
    return 0;
}
