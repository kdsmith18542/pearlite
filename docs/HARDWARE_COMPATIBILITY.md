# Hardware Compatibility

Pearlite mines on any GPU that `wgpu` supports through Vulkan, Metal or DX12, and
falls back to the CPU. Only the GTX 1080 has been measured so far. To test your
card, run:

```bash
cargo run -j 8 --release -p node -- bench --dim 256 --iters 10
```

The output shows the backend, the speed and whether the result matches the CPU
reference bit for bit.

## 1. Measured results and units

Pearlite reports speed in **PRLT H/s**, where 1 H is one INT8 multiply-accumulate
(MAC). `1 GOPS = 10^9 MAC/s = 10^9 PRLT H/s`, and one mining attempt is
`64^3 = 262,144` H.

Plain matrix multiplication on a GTX 1080 (Pascal, `sm_61`), bit-exact with the
CPU:

| Backend | Matrix size | Speed |
| :--- | :--- | ---: |
| Vulkan (WGSL) | 256×256 | 105.7 GOPS |
| Vulkan (WGSL) | 512×512 | 286.3 GOPS |
| CUDA (`__dp4a`) | 512×512 | 644.7 GOPS |

The card's measured peak for INT8 dot products is about 18,000 GOPS, so there is
room for faster kernels.

## 2. Support by vendor

| Backend | Status |
| :--- | :--- |
| NVIDIA, Vulkan | Measured on a GTX 1080 |
| NVIDIA, CUDA (optional) | Measured on a GTX 1080 |
| AMD, Vulkan | Expected to work with the same kernel; not benchmarked |
| Intel Arc, Vulkan | Expected to work with the same kernel; not benchmarked |
| Apple, Metal | Expected to work with the same kernel; not benchmarked |
| AMD, ROCm/HIP | Not available |
| CPU fallback | Works; the reference implementation |

To report a result for a new card, include the card, driver version, backend,
matrix size and the bit-exact check.

## 3. Mining speed

Both GPU backends run the whole attempt on the card: matrix generation,
multiplication, output commitment and work hash. The CPU prepares one seed per
nonce and re-checks each candidate before it is submitted.

GTX 1080, 12-core host, 64×64 matrices:

| Backend | Batch | Attempts/s | PRLT GH/s | CPU cores | GPU load |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Vulkan | 64 | 120,000 | 31.5 | 0.15 | not recorded |
| Vulkan | 1024 (default) | 331,000 | 86.8 | 0.18 | about 81% |
| Vulkan | 4096 | 355,000 | 93.0 | 0.16 | about 81% |
| CUDA | 64 | 316,000 | 82.8 | 1 | about 79% |
| CUDA | 1024 (default) | 323,000 | 84.8 | 1 | about 79% |
| CUDA | 4096 | 347,000 | 90.9 | 1 | about 79% |

On this card, Vulkan mines as fast as CUDA with much less CPU load, so the default
build is the better choice for mining.

## 4. Tuning

* **Batch size.** `PEARLITE_MINE_BATCH` (1 to 4096) sets the number of nonces per
  GPU launch. The default is 1024 on a GPU and 64 on the CPU. A batch of 1024 uses
  about 24 MB of GPU buffers, and 4096 about 96 MB.
* **Threads.** `pool-mine --threads N` runs N search threads, each with its own GPU
  backend. The default of 1 is enough for one GPU.
* **GPU errors.** If a GPU result differs from the CPU reference, the miner prints a
  message and continues on the CPU until it is restarted. Please report the card
  and driver.

To repeat the mining measurements:

```bash
cargo test -j 8 --release -p pouw-miner bench_mining -- --ignored --nocapture
```

## 5. Memory

* Mining needs very little VRAM: one attempt works on about 24 KiB of matrices. The
  design limit is 512 MB, so cards with 4 GB are enough.
* A paid job declares the VRAM it needs, 6,000 MB by default. `node run --vram-mb`
  sets your budget (default 6,000 MB), and the node skips jobs above it.

## 6. NVIDIA drivers and CUDA

* The R580 driver branch is the last one that supports Pascal cards.
* To build the CUDA backend for Pascal, use a CUDA toolkit that still targets
  `sm_61`, such as 12.x.
* The Vulkan backend does not need CUDA.

## 7. Requirements for GPU kernels

* Consensus never requires FP8, tensor cores or any other vendor-specific
  instruction.
* Every kernel must match the CPU reference (`gemm_cpu`) bit for bit.
* Vendor tensor paths, such as Vulkan cooperative matrices, may be added as an
  option if they meet that rule. `wgpu` 22, the version in use, exposes neither
  cooperative matrices nor the packed INT8 dot product in WGSL.
