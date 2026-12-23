#ifndef CUDA_PARITY_MATH_LIBS_H
#define CUDA_PARITY_MATH_LIBS_H

#include <dlfcn.h>
#include <stddef.h>

static inline void *open_toolkit_library(const char *v11, const char *v12, const char *v13, int *major) {
    const char *names[] = {v11, v12, v13};
    for (int i = 0; i < 3; i++) {
        void *lib = dlopen(names[i], RTLD_NOW);
        if (lib) {
            if (major) *major = 11 + i;
            return lib;
        }
    }
    return NULL;
}

static inline void *open_parity_cublas(void) {
    return open_toolkit_library("libcublas.so.11", "libcublas.so.12", "libcublas.so.13", NULL);
}

static inline void *open_parity_nvrtc(int *major) {
    return open_toolkit_library("libnvrtc.so.11.2", "libnvrtc.so.12", "libnvrtc.so.13", major);
}

#endif
