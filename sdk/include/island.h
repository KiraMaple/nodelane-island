#ifndef ISLAND_H
#define ISLAND_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ISLAND_ABI_VERSION 2

/* Generation-tagged value. Unloading invalidates the handle. */
typedef uint64_t IslandPlugin;

enum {
    ISLAND_LOG_DEBUG = 0,
    ISLAND_LOG_INFO  = 1,
    ISLAND_LOG_WARN  = 2,
    ISLAND_LOG_ERROR = 3
};

typedef struct IslandApi {
    uint32_t abi_version;
    uint32_t size; /* sizeof(IslandApi). New fields are appended. */

    /* Any thread. Returns 0 on success, negative on failure.
       The host copies event and payload before returning. NULL with len == 0
       delivers Lua nil. A non-NULL payload delivers exactly len bytes. */
    int (*post)(IslandPlugin plugin, const char* event, const char* payload, size_t len);
    void (*log)(IslandPlugin plugin, int level, const char* msg_utf8);

    /* ABI 2. Suspend the CPU watchdog during a blocking wait.
       Pair calls on the plugin thread. Pairs may nest. */
    void (*busy_begin)(IslandPlugin plugin);
    void (*busy_end)(IslandPlugin plugin);
} IslandApi;

#ifdef __cplusplus
}
#endif
#endif /* ISLAND_H */
