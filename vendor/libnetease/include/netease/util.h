#ifndef NE_UTIL_H
#define NE_UTIL_H
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

/* checked malloc — aborts on OOM (CLI tool, fail-loud is fine) */
static inline void *ne_xmalloc(size_t n) {
    void *p = malloc(n ? n : 1);
    if (!p) abort();
    return p;
}
static inline void *ne_xrealloc(void *p, size_t n) {
    void *q = realloc(p, n ? n : 1);
    if (!q) abort();
    return q;
}
static inline char *ne_xstrdup(const char *s) {
    char *d = ne_xmalloc(strlen(s) + 1);
    strcpy(d, s);
    return d;
}

/* millisecond / second unix timestamps */
int64_t ne_now_ms(void);
int64_t ne_now_unix(void);

/* sleep for ms milliseconds (Windows: Sleep; POSIX: nanosleep). no-op for
 * ms <= 0. Used by the optional request pacing / retry backoff. */
void ne_sleep_ms(int64_t ms);

/* thread-local storage keyword: GCC/Clang use __thread, MSVC __declspec(thread) */
#ifdef _MSC_VER
#define NE_THREAD_LOCAL __declspec(thread)
#else
#define NE_THREAD_LOCAL __thread
#endif

/* ── portable mutex ──────────────────────────────────────
 * Used to guard the process-global cookie jar against concurrent request
 * threads (Android/JNI and desktop can both drive libnetease from more than
 * one thread). pthread on POSIX/NDK, CRITICAL_SECTION on Windows. */
#ifdef _WIN32
#include <windows.h>
typedef CRITICAL_SECTION ne_mutex;
#define NE_MUTEX_INIT(m)   InitializeCriticalSection(&(m))
#define NE_MUTEX_LOCK(m)   EnterCriticalSection(&(m))
#define NE_MUTEX_UNLOCK(m) LeaveCriticalSection(&(m))
#define NE_MUTEX_DESTROY(m) DeleteCriticalSection(&(m))
#else
#include <pthread.h>
typedef pthread_mutex_t ne_mutex;
#define NE_MUTEX_INIT(m)   pthread_mutex_init(&(m), NULL)
#define NE_MUTEX_LOCK(m)   pthread_mutex_lock(&(m))
#define NE_MUTEX_UNLOCK(m) pthread_mutex_unlock(&(m))
#define NE_MUTEX_DESTROY(m) pthread_mutex_destroy(&(m))
#endif

/* ── portable one-time initialization ────────────────────
 * Statically initializable (NE_ONCE_INIT) and safe when several threads race
 * on the first call: ne_once_call() runs fn exactly once and waits until it
 * has completed on every other caller. Windows uses InterlockedCompareExchange
 * (no _WIN32_WINNT bump needed for SRWLOCK/InitOnce); POSIX uses pthread_once. */
#ifdef _WIN32
typedef volatile LONG ne_once_t;
#define NE_ONCE_INIT 0
static inline void ne_once_call(ne_once_t *once, void (*fn)(void)) {
    if (InterlockedCompareExchange(once, 2, 2) == 2) return;
    if (InterlockedCompareExchange(once, 1, 0) == 0) {
        fn();
        InterlockedExchange(once, 2);
    } else {
        while (InterlockedCompareExchange(once, 2, 2) != 2) Sleep(0);
    }
}
#else
typedef pthread_once_t ne_once_t;
#define NE_ONCE_INIT PTHREAD_ONCE_INIT
static inline void ne_once_call(ne_once_t *once, void (*fn)(void)) {
    pthread_once(once, fn);
}
#endif

/* POSIX string helpers MSVC lacks: strtok_s has the same signature as
 * strtok_r, _stricmp/_strnicmp are the case-insensitive comparisons */
#ifdef _MSC_VER
#define strtok_r strtok_s
#define strcasecmp _stricmp
#define strncasecmp _strnicmp
#endif
#endif
