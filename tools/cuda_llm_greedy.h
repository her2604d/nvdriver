#pragma once
#include <cmath>
#include <cstdio>

// Match the device kernel's first-maximum tie rule. Feed a valid index to the
// next decode step even when a readback fails, while preserving the failure.
static inline int checked_greedy_token(const float *row, int vocab, bool &valid,
                                       const int *device_token = nullptr) {
    int best = 0;
    for (int i = 0; i < vocab; ++i) {
        if (!std::isfinite(row[i])) {
            if (valid) std::fprintf(stderr, "Nonfinite greedy logit at vocabulary index %d\n", i);
            valid = false;
            return 0;
        }
        if (row[i] > row[best]) best = i;
    }
    if (device_token && *device_token != best) {
        if (valid) std::fprintf(stderr, "Greedy token mismatch: device=%d expected=%d\n", *device_token, best);
        valid = false;
    }
    return best;
}
