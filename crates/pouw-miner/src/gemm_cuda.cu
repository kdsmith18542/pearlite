//! Optional CUDA acceleration (`cuda` feature).
//!
//! Compiled only when the `cuda` feature is enabled and the CUDA toolkit (`nvcc`)
//! is installed. Produces bit-identical `INT8 x INT8 -> INT32` GEMM results to
//! `gemm_cpu` / the WGSL kernel: `__dp4a` accumulates in the same wrapping `i32`
//! arithmetic, so association order cannot change results modulo 2^32.

#include <cuda_runtime.h>
#include <cstdint>

#define BLOCK 64
#define KTILE 16
#define KG 4 // KTILE / 4 packed i8 groups

// Persistent device scratch so mining loops don't pay cudaMalloc per nonce.
static int8_t* g_a = nullptr;
static int8_t* g_b = nullptr;
static int32_t* g_c = nullptr;
static size_t g_cap = 0;

__global__ void gemm_int8_kernel(const int8_t* __restrict__ a,
                                const int8_t* __restrict__ b,
                                int32_t* __restrict__ c,
                                int n) {
    // `blockIdx.z` selects one of `count` matrices packed back to back, so one
    // launch computes a whole mining batch.
    const size_t off = (size_t)blockIdx.z * (size_t)n * (size_t)n;
    a += off;
    b += off;
    c += off;
    // tile_a: [k-group][BLOCK rows]; tile_b: [k-group][BLOCK cols].
    // Transposed layout lets the inner loop use aligned 128-bit shared loads.
    __align__(16) __shared__ int tile_a[KG * BLOCK];
    __align__(16) __shared__ int tile_b[KG * BLOCK];

    const int tx = threadIdx.x; // 0..15
    const int ty = threadIdx.y; // 0..15
    const int tid = ty * 16 + tx;
    const int row0 = blockIdx.y * BLOCK;
    const int col0 = blockIdx.x * BLOCK;

    int acc[4][4];
#pragma unroll
    for (int i = 0; i < 4; i++)
#pragma unroll
        for (int j = 0; j < 4; j++) acc[i][j] = 0;

    for (int k0 = 0; k0 < n; k0 += KTILE) {
        for (int idx = tid; idx < BLOCK * KG; idx += 256) {
            const int r = idx >> 2;
            const int g = idx & 3;
            const int gr = row0 + r;
            const int base = k0 + g * 4;
            int w = 0;
#pragma unroll
            for (int j = 0; j < 4; j++) {
                const int kk = base + j;
                const int v = (gr < n && kk < n) ? (int)a[gr * n + kk] : 0;
                w |= (v & 0xff) << (j * 8);
            }
            tile_a[g * BLOCK + r] = w;
        }
        for (int idx = tid; idx < BLOCK * KG; idx += 256) {
            const int cix = idx >> 2;
            const int g = idx & 3;
            const int gc = col0 + cix;
            int w = 0;
#pragma unroll
            for (int j = 0; j < 4; j++) {
                const int kk = k0 + g * 4 + j;
                const int v = (kk < n && gc < n) ? (int)b[kk * n + gc] : 0;
                w |= (v & 0xff) << (j * 8);
            }
            tile_b[g * BLOCK + cix] = w;
        }
        __syncthreads();

#pragma unroll
        for (int g = 0; g < KG; g++) {
            const int4 av = *reinterpret_cast<const int4*>(&tile_a[g * BLOCK + ty * 4]);
            const int4 bv = *reinterpret_cast<const int4*>(&tile_b[g * BLOCK + tx * 4]);
            acc[0][0] = __dp4a(av.x, bv.x, acc[0][0]);
            acc[0][1] = __dp4a(av.x, bv.y, acc[0][1]);
            acc[0][2] = __dp4a(av.x, bv.z, acc[0][2]);
            acc[0][3] = __dp4a(av.x, bv.w, acc[0][3]);
            acc[1][0] = __dp4a(av.y, bv.x, acc[1][0]);
            acc[1][1] = __dp4a(av.y, bv.y, acc[1][1]);
            acc[1][2] = __dp4a(av.y, bv.z, acc[1][2]);
            acc[1][3] = __dp4a(av.y, bv.w, acc[1][3]);
            acc[2][0] = __dp4a(av.z, bv.x, acc[2][0]);
            acc[2][1] = __dp4a(av.z, bv.y, acc[2][1]);
            acc[2][2] = __dp4a(av.z, bv.z, acc[2][2]);
            acc[2][3] = __dp4a(av.z, bv.w, acc[2][3]);
            acc[3][0] = __dp4a(av.w, bv.x, acc[3][0]);
            acc[3][1] = __dp4a(av.w, bv.y, acc[3][1]);
            acc[3][2] = __dp4a(av.w, bv.z, acc[3][2]);
            acc[3][3] = __dp4a(av.w, bv.w, acc[3][3]);
        }
        __syncthreads();
    }

#pragma unroll
    for (int i = 0; i < 4; i++) {
        const int r = row0 + ty * 4 + i;
        if (r >= n) continue;
#pragma unroll
        for (int j = 0; j < 4; j++) {
            const int cix = col0 + tx * 4 + j;
            if (cix < n) c[r * n + cix] = acc[i][j];
        }
    }
}

extern "C" int pearlite_cuda_available(void) {
    int count = 0;
    if (cudaGetDeviceCount(&count) != cudaSuccess) return 0;
    return count > 0 ? 1 : 0;
}

// One launch for `count` independent GEMMs. `a`, `b` are count matrices of
// n*n int8 packed back to back; `c` is count matrices of n*n int32. Batch
// amortises the per-call launch/synchronise cost that otherwise dominates at
// the 64x64 consensus dimension.
extern "C" int pearlite_cuda_gemm_batch(const int8_t* a,
                                        const int8_t* b,
                                        int32_t* c,
                                        int n,
                                        int count) {
    const size_t mat_bytes = (size_t)n * (size_t)n;
    const size_t need = mat_bytes * (size_t)count;
    if (need > g_cap) {
        if (g_a) cudaFree(g_a);
        if (g_b) cudaFree(g_b);
        if (g_c) cudaFree(g_c);
        g_a = nullptr;
        g_b = nullptr;
        g_c = nullptr;
        g_cap = 0;
        if (cudaMalloc(&g_a, need) != cudaSuccess) return -1;
        if (cudaMalloc(&g_b, need) != cudaSuccess) return -2;
        if (cudaMalloc(&g_c, need * sizeof(int32_t)) != cudaSuccess) return -3;
        g_cap = need;
    }

    if (cudaMemcpy(g_a, a, need, cudaMemcpyHostToDevice) != cudaSuccess) return -4;
    if (cudaMemcpy(g_b, b, need, cudaMemcpyHostToDevice) != cudaSuccess) return -5;

    const dim3 grid((n + BLOCK - 1) / BLOCK, (n + BLOCK - 1) / BLOCK, (unsigned)count);
    const dim3 block(16, 16);
    gemm_int8_kernel<<<grid, block>>>(g_a, g_b, g_c, n);
    if (cudaDeviceSynchronize() != cudaSuccess) return -6;
    if (cudaMemcpy(c, g_c, need * sizeof(int32_t), cudaMemcpyDeviceToHost) != cudaSuccess)
        return -7;
    return 0;
}

extern "C" int pearlite_cuda_gemm(const int8_t* a, const int8_t* b, int32_t* c, int n) {
    return pearlite_cuda_gemm_batch(a, b, c, n, 1);
}
