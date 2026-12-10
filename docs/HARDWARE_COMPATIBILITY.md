# Pearlite (`PRLT`) — Hardware Compatibility & Kernel Strategy

A primary goal of this project is **avoiding Pearl v4's hardware lock-in** (where strict FP8 tensor profiles exclude consumer GPUs).

## Target Hardware Matrix

| Vendor / Architecture | Baseline Backend (`wgpu`) | Optional High-Throughput Backend | Status |
| :--- | :--- | :--- | :--- |
| **NVIDIA Pascal (GTX 1060 / 1070 / 1080 / 1080 Ti)** | Vulkan (`wgpu`, tested on GTX 1080) | CUDA (`cudarc`, Phase 3) | **Verified** |
| **NVIDIA RTX 20 / 30 / 40 / 50-series** | Vulkan (`wgpu`) | CUDA (`cudarc`, Phase 3) | Supported |
| **NVIDIA Data Center (Hopper / Blackwell / Ampere)** | Vulkan (`wgpu`) | CUDA (`cudarc`, Phase 3) | Supported |
| **AMD Radeon RX 6000 / 7000 / 8000 (RDNA 2/3/4)** | Vulkan (`wgpu`) | ROCm / HIP (Phase 3) | Supported |
| **Intel Arc (Alchemist / Battlemage)** | Vulkan (`wgpu`) | — | Supported |
| **Apple Silicon (M1 / M2 / M3 / M4)** | Metal (`wgpu`) | — | Supported |
| **Headless / CI / Verifier Nodes** | CPU Fallback (`gemm_cpu`) | — | Supported |

## Pascal (`GTX 10-series`) Compatibility Review
* **Recommended Backend:** `wgpu` over **Vulkan** (no CUDA toolkit required; standard NVIDIA driver works out of the box).
* **Kernel Fit:** The 16×16 shared-memory tiled WGSL kernel (`256` threads/workgroup, `2 KB` workgroup shared memory) fits comfortably within Pascal's `1024`-thread workgroup limit and `48 KB` SM shared memory.
* **Observed Baseline (`GTX 1080`, `256×256` `INT8` GEMM, 10 iters):** `9.204 GOPS` (`0.0365s`), **100% bit-exact CPU match**.
* **Recommended Devnet/Test Parameters:** Use `--dim 64` or `--dim 128` for fast block times without triggering GPU driver timeouts.

## Why `wgpu` + `INT8`?

1. **Zero Proprietary SDK Requirement:** Anyone with standard Vulkan/Metal/DX12 graphics drivers can mine or run benchmarks out of the box—no multi-gigabyte CUDA toolkit installation required for baseline participation.
2. **Consistent Consensus Across Silicon:** Because WGSL `i32` multiplication and addition are deterministic across all compliant Vulkan/Metal/DX12 drivers, an AMD RX 7800 XT, an NVIDIA RTX 4070, and a CPU verifier produce **100% bit-identical** matrix outputs.
3. **Future-Proof Optimization:** Optional CUDA/ROCm kernels in Phase 3 can use hardware `dp4a` (`__dp4a`) integer dot-product instructions for higher hashrate while still producing the exact same `INT32` matrix commitment.
