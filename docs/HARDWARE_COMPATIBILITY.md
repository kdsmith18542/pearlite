# Pearlite (`PRLT`) — Hardware Compatibility & Kernel Strategy

A primary goal of this project is **avoiding Pearl v4's hardware lock-in** (where strict FP8 tensor profiles exclude consumer GPUs).

## Target Hardware Matrix

| Vendor / Architecture | Baseline Backend (`wgpu`) | Optional High-Throughput Backend | Status |
| :--- | :--- | :--- | :--- |
| **NVIDIA RTX 20 / 30 / 40 / 50-series** | Vulkan (`wgpu`) | CUDA (`cudarc`, Phase 3) | Supported |
| **NVIDIA Data Center (Hopper / Blackwell / Ampere)** | Vulkan (`wgpu`) | CUDA (`cudarc`, Phase 3) | Supported |
| **AMD Radeon RX 6000 / 7000 / 8000 (RDNA 2/3/4)** | Vulkan (`wgpu`) | ROCm / HIP (Phase 3) | Supported |
| **Intel Arc (Alchemist / Battlemage)** | Vulkan (`wgpu`) | — | Supported |
| **Apple Silicon (M1 / M2 / M3 / M4)** | Metal (`wgpu`) | — | Supported |
| **Headless / CI / Verifier Nodes** | CPU Fallback (`gemm_cpu`) | — | Supported |

## Why `wgpu` + `INT8`?

1. **Zero Proprietary SDK Requirement:** Anyone with standard Vulkan/Metal/DX12 graphics drivers can mine or run benchmarks out of the box—no multi-gigabyte CUDA toolkit installation required for baseline participation.
2. **Consistent Consensus Across Silicon:** Because WGSL `i32` multiplication and addition are deterministic across all compliant Vulkan/Metal/DX12 drivers, an AMD RX 7800 XT, an NVIDIA RTX 4070, and a CPU verifier produce **100% bit-identical** matrix outputs.
3. **Future-Proof Optimization:** Optional CUDA/ROCm kernels in Phase 3 can use hardware `dp4a` (`__dp4a`) integer dot-product instructions for higher hashrate while still producing the exact same `INT32` matrix commitment.
