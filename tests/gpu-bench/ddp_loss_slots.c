/* Inspect the CUDA launch arguments without loading libcuda. */
#define main training_main
#include "../../tools/cuda_ddp_training_parity.c"
#undef main

static int mean_loss_tag;
static CUdeviceptr slots[NUM_STEPS];
static unsigned seen;

/* Keep the driver callback boundary when optimizing the fixture. */
static __attribute__((noinline)) CUresult
record_launch(CUfunction fn, unsigned int gx, unsigned int gy, unsigned int gz,
              unsigned int bx, unsigned int by, unsigned int bz, unsigned int shared,
              CUstream stream, void **args, void **extra)
{
    (void)gx; (void)gy; (void)gz;
    (void)bx; (void)by; (void)bz;
    (void)shared; (void)stream; (void)extra;
    if (fn == &mean_loss_tag) {
        if (seen >= NUM_STEPS)
            return 1;
        slots[seen++] = *(CUdeviceptr *)args[1];
    }
    return 0;
}

static int mock_gemm(cublasHandle_t handle, int op_a, int op_b, int m, int n, int k,
                     const void *alpha, const void *a, int type_a, int lda,
                     const void *b, int type_b, int ldb, const void *beta, void *c,
                     int type_c, int ldc, int compute, int algorithm)
{
    (void)handle; (void)op_a; (void)op_b; (void)m; (void)n; (void)k;
    (void)alpha; (void)a; (void)type_a; (void)lda; (void)b; (void)type_b; (void)ldb;
    (void)beta; (void)c; (void)type_c; (void)ldc; (void)compute; (void)algorithm;
    return 0;
}

int main(void)
{
    const CUdeviceptr base = UINT64_C(0x100002000);
    GpuWorker worker = {
        .cuLaunchKernel = record_launch, .cublasGemmEx = mock_gemm,
        .fn_mean_loss = &mean_loss_tag, .d_loss_history = base,
    };
    for (unsigned step = 0; step < NUM_STEPS; step++)
        enqueue_fwd_bwd(&worker, step);
    if (seen != NUM_STEPS)
        return 1;
    for (unsigned step = 0; step < NUM_STEPS; step++) {
        if (slots[step] != base + step * sizeof(float))
            return 1;
    }
    return 0;
}
