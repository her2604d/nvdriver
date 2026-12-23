/* Replace dynamic loading in the probe binary, stopping before any device call. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

void *__wrap_dlopen(const char *name, int flags) {
    (void)flags;
    const char *available = getenv("FIXTURE_LIBS");
    char key[64];
    if (snprintf(key, sizeof(key), ":%s:", name) >= (int)sizeof(key)) exit(92);
    if (!strstr(available, key)) return NULL;
    puts(name);
    return (void *)name;
}

void *__wrap_dlsym(void *handle, const char *name) {
    (void)handle;
    (void)name;
    exit(0);
}
