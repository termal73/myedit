/*
 * SEH barrier around every call from My Edit into EmEditor-compatible
 * plug-in code. A structured exception (access violation, C++ exception,
 * illegal instruction...) raised inside the plug-in is caught here and
 * reported to Rust as -1 plus the exception code, instead of tearing the
 * whole editor down. Stack overflows and fail-fast reports are not caught:
 * the process state cannot be trusted after them.
 */
#include <windows.h>
#include <commctrl.h>
#include <string.h>

typedef void(__stdcall *PFN_ONCOMMAND)(HWND);
typedef BOOL(__stdcall *PFN_QUERYSTATUS)(HWND, BOOL *);
typedef void(__stdcall *PFN_ONEVENTS)(HWND, UINT, LPARAM);
typedef UINT(__stdcall *PFN_GETID)(void);
typedef LRESULT(__stdcall *PFN_PLUGINPROC)(HWND, UINT, WPARAM, LPARAM);

#ifndef STATUS_STACK_BUFFER_OVERRUN
#define STATUS_STACK_BUFFER_OVERRUN ((DWORD)0xC0000409L)
#endif

static int mye_filter(EXCEPTION_POINTERS *ep, DWORD *code)
{
    DWORD c = ep->ExceptionRecord->ExceptionCode;
    *code = c;
    if (c == EXCEPTION_STACK_OVERFLOW || c == STATUS_STACK_BUFFER_OVERRUN)
        return EXCEPTION_CONTINUE_SEARCH;
    return EXCEPTION_EXECUTE_HANDLER;
}

int mye_call_oncommand(void *f, HWND view, DWORD *code)
{
    __try {
        ((PFN_ONCOMMAND)f)(view);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

int mye_call_querystatus(void *f, HWND view, BOOL *checked, BOOL *ret, DWORD *code)
{
    __try {
        *ret = ((PFN_QUERYSTATUS)f)(view, checked);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

int mye_call_onevents(void *f, HWND view, UINT ev, LPARAM lp, DWORD *code)
{
    __try {
        ((PFN_ONEVENTS)f)(view, ev, lp);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

int mye_call_getid(void *f, UINT *ret, DWORD *code)
{
    __try {
        *ret = ((PFN_GETID)f)();
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

int mye_call_pluginproc(void *f, HWND h, UINT msg, WPARAM wp, LPARAM lp, LRESULT *ret, DWORD *code)
{
    __try {
        *ret = ((PFN_PLUGINPROC)f)(h, msg, wp, lp);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

/* Window procedure of a plug-in window (custom bar client) reached through
 * its subclass chain: DefSubclassProc runs the plug-in's own procedure. */
int mye_call_defsubclass(HWND h, UINT msg, WPARAM wp, LPARAM lp, LRESULT *ret, DWORD *code)
{
    __try {
        *ret = DefSubclassProc(h, msg, wp, lp);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

/* Copies plug-in memory that has already been bounds-checked against the
 * sizes the plug-in declared; a stale or bogus pointer faults here, inside
 * the barrier, rather than in Rust code. */
int mye_copy(void *dst, const void *src, SIZE_T n, DWORD *code)
{
    __try {
        memcpy(dst, src, n);
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

/* Length of the NUL-terminated wide string at p, at most max units. A
 * bogus pointer or a string running into unmapped memory faults here,
 * inside the barrier. */
int mye_wcslen(const WCHAR *p, SIZE_T max, SIZE_T *len, DWORD *code)
{
    __try {
        SIZE_T n = 0;
        while (n < max && p[n] != 0)
            n++;
        *len = n;
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

/* Length of the NUL-terminated byte string at p, at most max bytes. */
int mye_strlen(const char *p, SIZE_T max, SIZE_T *len, DWORD *code)
{
    __try {
        SIZE_T n = 0;
        while (n < max && p[n] != 0)
            n++;
        *len = n;
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}

/* LoadLibraryExW inside the barrier: a plug-in whose DllMain (or TLS
 * callback) raises while loading is reported instead of ending the app.
 * *err is GetLastError() right after the call. */
int mye_load_library(const WCHAR *path, DWORD flags, HMODULE *ret, DWORD *err, DWORD *code)
{
    __try {
        *ret = LoadLibraryExW(path, NULL, flags);
        *err = GetLastError();
        return 0;
    } __except (mye_filter(GetExceptionInformation(), code)) {
        return -1;
    }
}
