// 直接 LoadLibrary + 调 ImeInquire / ImeSelect 等的探针（不依赖 imm32 装载）
#include <windows.h>
#include <stdio.h>

typedef struct { DWORD dwPrivateDataSize, fdwProperty, fdwConversionCaps, fdwSentenceCaps, fdwUICaps, fdwSCSCaps, fdwSelectCaps; } IMEINFO;
typedef BOOL (WINAPI *PFN_INQ)(IMEINFO*, LPWSTR, DWORD);

int main(int argc, char **argv) {
    const wchar_t *path = argc > 1 ? L"" : NULL;
    wchar_t wpath[1024];
    MultiByteToWideChar(CP_UTF8, 0, argc > 1 ? argv[1] : "C:\\Windows\\System32\\feihe_ime.dll", -1, wpath, 1024);
    HMODULE h = LoadLibraryW(wpath);
    if (!h) { printf("LoadLibrary failed err=%lu\n", GetLastError()); return 1; }
    printf("LoadLibrary OK %p\n", (void*)h);
    PFN_INQ fn = (PFN_INQ)GetProcAddress(h, "ImeInquire");
    if (!fn) { printf("GetProcAddress(ImeInquire) failed err=%lu\n", GetLastError()); return 1; }
    IMEINFO info; wchar_t cls[256] = {0};
    BOOL r = fn(&info, cls, 0);
    printf("ImeInquire -> %d, cls=%ls, prop=0x%lx conv=0x%lx uicaps=0x%lx sel=0x%lx\n",
           r, cls, info.fdwProperty, info.fdwConversionCaps, info.fdwUICaps, info.fdwSelectCaps);
    return 0;
}
