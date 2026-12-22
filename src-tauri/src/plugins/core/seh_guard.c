/* SEH guard for plugin process() calls (see plugins::core::crash_protection).
 * Rust has no __try/__except; this is the whole shim. x64 SEH is table-based,
 * so entering the guard costs nothing per call. */
#include <windows.h>

static int relight_seh_filter(unsigned long code) {
    switch (code) {
    case EXCEPTION_ACCESS_VIOLATION:
    case EXCEPTION_IN_PAGE_ERROR:
    case EXCEPTION_ILLEGAL_INSTRUCTION:
    case EXCEPTION_PRIV_INSTRUCTION:
    case EXCEPTION_INT_DIVIDE_BY_ZERO:
        return EXCEPTION_EXECUTE_HANDLER;
    default:
        /* Breakpoints, stack overflow, C++ exceptions, ...: not ours. */
        return EXCEPTION_CONTINUE_SEARCH;
    }
}

/* Calls f(ctx). Returns 0, or the exception code of a caught fault. */
unsigned long relight_seh_call(void (*f)(void *), void *ctx) {
    unsigned long code = 0;
    __try {
        f(ctx);
    } __except (relight_seh_filter(code = GetExceptionCode())) {
        return code;
    }
    return 0;
}
