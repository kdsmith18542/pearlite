# Pearlite (`PRLT`) — Hardware Compatibility & Kernel Strategy

A primary goal of this project is **avoiding Pearl v4's hardware lock-in** (where strict FP8 tensor profiles exclude consumer GPUs).

## Target Hardware Matrix

| Vendor / Architecture | Baseline Backend (`wgpu`) | Optional High-Throughput Backend | Status |
| :--- | :--- | :--- | :--- |
| **NVIDIA Pascal (GTX 1060 / 1070 / 1080 / 1080 Ti)** | Vulkan (`wgpu`, tested on GTX 1080) | CUDA (`__dp4a`, feature `cuda`) | **Verified** |
| **NVIDIA RTX 20 / 30 / 40 / 50-series** | Vulkan (`wgpu`) | CUDA (`__dp4a`, feature `cuda`) | Supported |
| **NVIDIA Data Center (Hopper / Blackwell / Ampere)** | Vulkan (`wgpu`) | CUDA (`__dp4a`, feature `cuda`) | Supported |
| **AMD Radeon RX 6000 / 7000 / 8000 (RDNA 2/3/4)** | Vulkan (`wgpu`) | ROCm / HIP (planned) | Supported |
| **Intel Arc (Alchemist / Battlemage)** | Vulkan (`wgpu`) | — | Supported |
| **Apple Silicon (M1 / M2 / M3 / M4)** | Metal (`wgpu`) | — | Supported |
| **Headless / CI / Verifier Nodes** | CPU Fallback (`gemm_cpu`) | — | Supported |

## Pascal (`GTX 10-series`) Compatibility Review
* **Recommended Backend:** `wgpu` over **Vulkan** (no CUDA toolkit required; standard NVIDIA driver works out of the box).
* **Kernel Fit:** The 16×16 shared-memory tiled WGSL kernel (`256` threads/workgroup, `2 KB` workgroup shared memory) fits comfortably within Pascal's `1024`-thread workgroup limit and `48 KB` SM shared memory.
* **Observed Baseline (`GTX 1080`, Vulkan):** `113.544 GOPS` at `256×256` (100 iters), `269.638 GOPS` at `512×512` (20 iters), **100% bit-exact CPU match**. Reusable GPU buffers (allocated once per matrix dimension) removed per-nonce allocation overhead; 4×4 register blocking per thread (64×64 output block) cut shared-memory traffic. Together that is a ~29× improvement over the initial `9.204 GOPS` kernel.
* **Block Certificate Dimension:** fixed by consensus at `POUW_MATRIX_DIM = 64` (`consensus::POUW_MATRIX_DIM`), so miners cannot lower their work by choosing a smaller matrix. `--dim` remains available for `bench` only.
* **Optional CUDA Backend (`--features cuda`):** Requires the CUDA toolkit at build time (`PEARLITE_CUDA_ARCH` selects the target, default `sm_61` for Pascal). The `__dp4a` kernel measured `246.837 GOPS` at `256×256` and `559.270 GOPS` at `512×512` on the GTX 1080, still 100% bit-exact against the CPU reference.

## Mining Throughput vs. "Hash Rate"
Hash rate (`H/s`, `TH/s`) is only meaningful within one proof-of-work algorithm. Pearlite's PoW is a deterministic `INT8 × INT8 → INT32` GEMM followed by a BLAKE3 output commitment, so the honest metric is **INT8 GEMM throughput (GOPS)**, not SHA-style hashes per second.

Each mining nonce costs one `dim³` GEMM (`2 · dim³` integer ops), so nonce rate ≈ `GOPS · 10⁹ / (2 · dim³)`:

| Matrix dim | GEMM throughput | Approx. nonces/s |
| :--- | :--- | :--- |
| `64` | `~5.1 GOPS` | `~5,900` (measured end-to-end on GTX 1080) |
| `128` | `~30 GOPS` | `~7,200` |
| `256` | `~114 GOPS` | `~3,400` |
| `512` | `~270 GOPS` | `~1,000` |

A comparison with Pearl's `13-14 TH/s` on the same card is **not apples-to-apples**: that figure is denominated in Pearl's own PoW unit, while ours is denominated in INT8 tensor work. The GTX 1080's Pascal `dp4a` INT8 hardware can reach tens of TOPS with a specialized kernel, so the portable WGSL baseline still has large headroom (dot4 packed math, register blocking, larger tiles).

## Why `wgpu` + `INT8`?

1. **Zero Proprietary SDK Requirement:** Anyone with standard Vulkan/Metal/DX12 graphics drivers can mine or run benchmarks out of the box—no multi-gigabyte CUDA toolkit installation required for baseline participation.
2. **Consistent Consensus Across Silicon:** Because WGSL `i32` multiplication and addition are deterministic across all compliant Vulkan/Metal/DX12 drivers, an AMD RX 7800 XT, an NVIDIA RTX 4070, and a CPU verifier produce **100% bit-identical** matrix outputs.
3. **Future-Proof Optimization:** Optional CUDA/ROCm kernels in Phase 3 can use hardware `dp4a` (`__dp4a`) integer dot-product instructions for higher hashrate while still producing the exact same `INT32` matrix commitment.
