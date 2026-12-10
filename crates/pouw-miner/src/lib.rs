use anyhow::Result;
use consensus::{
    compute_spot_check_dot, compute_work_hash, derive_spot_check_indices, generate_matrices,
    generate_matrices_into, hash_i32_output, BlockHeader, PouwCertificate, PouwMode, SpotCheck,
    SPOT_CHECK_COUNT,
};
use std::sync::Mutex;
use std::time::Instant;
use utxo::Hash;

pub use consensus::ComputeJobPayload;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct GemmParams {
    dim: u32,
}

/// Reusable GPU buffers, so mining loops don't re-allocate every batch.
/// `capacity` is the number of i32 output elements the buffers hold
/// (`dim * dim * count`).
struct GemmBuffers {
    dim: u32,
    capacity: usize,
    params: wgpu::Buffer,
    a: wgpu::Buffer,
    b: wgpu::Buffer,
    c: wgpu::Buffer,
    staging: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

pub struct WgpuBackend {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub pipeline: wgpu::ComputePipeline,
    pub bind_group_layout: wgpu::BindGroupLayout,
    pub adapter_name: String,
    pub backend_name: String,
    buffers: Mutex<Option<GemmBuffers>>,
}

pub enum ComputeBackend {
    Wgpu(Box<WgpuBackend>),
    #[cfg(feature = "cuda")]
    Cuda,
    CpuFallback,
}

impl ComputeBackend {
    /// Initialize cross-vendor GPU compute via wgpu (Vulkan/Metal/DX12), falling back to CPU if unavailable.
    /// When built with the `cuda` feature, an available NVIDIA CUDA device takes priority.
    pub fn new_auto() -> Self {
        #[cfg(feature = "cuda")]
        if cuda::available() {
            return Self::Cuda;
        }
        match pollster::block_on(Self::try_init_wgpu()) {
            Ok(gpu) => gpu,
            Err(_) => Self::CpuFallback,
        }
    }

    async fn try_init_wgpu() -> Result<Self> {
        let instance = wgpu::Instance::default();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
            .ok_or_else(|| anyhow::anyhow!("no wgpu adapter found"))?;

        let info = adapter.get_info();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default(), None)
            .await?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gemm_int8_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gemm_int8.wgsl").into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gemm_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gemm_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("gemm_pipeline"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: "main",
            compilation_options: Default::default(),
            cache: None,
        });

        Ok(Self::Wgpu(Box::new(WgpuBackend {
            device,
            queue,
            pipeline,
            bind_group_layout,
            adapter_name: info.name,
            backend_name: format!("{:?}", info.backend),
            buffers: Mutex::new(None),
        })))
    }

    pub fn description(&self) -> String {
        match self {
            Self::Wgpu(gpu) => format!("GPU: {} ({})", gpu.adapter_name, gpu.backend_name),
            #[cfg(feature = "cuda")]
            Self::Cuda => "GPU: CUDA (NVIDIA, dp4a INT8)".to_string(),
            Self::CpuFallback => "CPU Fallback (no Vulkan/GPU adapter)".to_string(),
        }
    }

    /// Full mining batch on the GPU: matrix XOF, GEMM, output commitment and
    /// work hash. Returns `None` when the backend has no GPU batch path, in
    /// which case the miner uses the CPU reference loop. The caller must verify
    /// a winning item with the CPU reference before submitting it.
    #[cfg_attr(not(feature = "cuda"), allow(unused_variables))]
    pub fn mine_batch_hashes(&self, seeds: &[Hash], dim: u32) -> Option<(Vec<Hash>, Vec<Hash>)> {
        match self {
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::mine_batch(seeds, dim),
            _ => None,
        }
    }

    /// Compute C = A * B (N x N, INT8 -> INT32) using GPU (if available) or CPU fallback.
    pub fn gemm_int8(&self, a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
        match self {
            Self::Wgpu(_) => self.gemm_int8_batch(a, b, dim, 1),
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::gemm(a, b, dim),
            Self::CpuFallback => gemm_cpu(a, b, dim),
        }
    }

    /// Compute `count` independent N x N GEMMs in one backend call.
    ///
    /// `a` and `b` hold `count` matrices packed back to back and the result is
    /// the concatenation of the `count` outputs. One launch and one
    /// synchronisation serve the whole batch, amortising the per-call overhead
    /// that otherwise dominates at the 64x64 mining dimension. Non-GPU backends
    /// loop.
    pub fn gemm_int8_batch(&self, a: &[i8], b: &[i8], dim: u32, count: usize) -> Vec<i32> {
        match self {
            Self::Wgpu(gpu) => Self::wgpu_gemm(gpu, a, b, dim, count),
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::gemm_batch(a, b, dim, count),
            Self::CpuFallback => {
                let mat = (dim as usize) * (dim as usize);
                let mut out = Vec::with_capacity(mat * count);
                for i in 0..count {
                    let start = i * mat;
                    let one = gemm_cpu(&a[start..start + mat], &b[start..start + mat], dim);
                    out.extend_from_slice(&one);
                }
                out
            }
        }
    }

    fn wgpu_gemm(gpu: &WgpuBackend, a: &[i8], b: &[i8], dim: u32, count: usize) -> Vec<i32> {
        let device = &gpu.device;
        let queue = &gpu.queue;
        let pipeline = &gpu.pipeline;
        let n = dim as usize;
        let mat = n * n;
        let elems = mat * count;
        let a_packed = pack_i8_to_u32(a);
        let b_packed = pack_i8_to_u32(b);
        let out_size = (elems * std::mem::size_of::<i32>()) as u64;

        // Serialize access and reuse buffers across calls (mining loops call this per nonce).
        let mut cache = gpu.buffers.lock().unwrap();
        if cache
            .as_ref()
            .is_none_or(|bufs| bufs.dim != dim || bufs.capacity < elems)
        {
            let params = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("params"),
                size: std::mem::size_of::<GemmParams>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let a_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mat_a"),
                size: (a_packed.len() * 4) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let b_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mat_b"),
                size: (b_packed.len() * 4) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let c_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mat_c"),
                size: out_size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("staging"),
                size: out_size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("gemm_bg"),
                layout: &gpu.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: a_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: b_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: c_buf.as_entire_binding(),
                    },
                ],
            });
            *cache = Some(GemmBuffers {
                dim,
                capacity: elems,
                params,
                a: a_buf,
                b: b_buf,
                c: c_buf,
                staging,
                bind_group,
            });
        }
        let bufs = cache.as_ref().unwrap();
        queue.write_buffer(&bufs.params, 0, bytemuck::bytes_of(&GemmParams { dim }));
        queue.write_buffer(&bufs.a, 0, bytemuck::cast_slice(&a_packed));
        queue.write_buffer(&bufs.b, 0, bytemuck::cast_slice(&b_packed));

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bufs.bind_group, &[]);
            let wg = dim.div_ceil(64);
            pass.dispatch_workgroups(wg, wg, count as u32);
        }
        encoder.copy_buffer_to_buffer(&bufs.c, 0, &bufs.staging, 0, out_size);
        queue.submit(Some(encoder.finish()));

        let slice = bufs.staging.slice(..out_size);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        device.poll(wgpu::Maintain::Wait);
        rx.recv().unwrap().unwrap();

        let data = slice.get_mapped_range();
        let result: Vec<i32> = bytemuck::cast_slice(&data).to_vec();
        drop(data);
        bufs.staging.unmap();
        result
    }
}

#[cfg(feature = "cuda")]
mod cuda {
    use crate::Hash;

    extern "C" {
        fn pearlite_cuda_available() -> i32;
        fn pearlite_cuda_gemm(a: *const i8, b: *const i8, c: *mut i32, n: i32) -> i32;
        fn pearlite_cuda_gemm_batch(
            a: *const i8,
            b: *const i8,
            c: *mut i32,
            n: i32,
            count: i32,
        ) -> i32;
        fn pearlite_cuda_mine_batch(
            seeds: *const u8,
            n: i32,
            count: i32,
            commitments: *mut u8,
            work: *mut u8,
        ) -> i32;
    }

    pub fn available() -> bool {
        unsafe { pearlite_cuda_available() == 1 }
    }

    /// Matrix XOF + GEMM + output/work hashes for a whole batch of seeds.
    pub fn mine_batch(seeds: &[Hash], dim: u32) -> Option<(Vec<Hash>, Vec<Hash>)> {
        let count = seeds.len();
        let mut flat = Vec::with_capacity(count * 32);
        for s in seeds {
            flat.extend_from_slice(s);
        }
        let mut commit = vec![0u8; count * 32];
        let mut work = vec![0u8; count * 32];
        let rc = unsafe {
            pearlite_cuda_mine_batch(
                flat.as_ptr(),
                dim as i32,
                count as i32,
                commit.as_mut_ptr(),
                work.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return None;
        }
        let to_hashes = |bytes: &[u8]| -> Vec<Hash> {
            (0..count)
                .map(|i| {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(&bytes[i * 32..(i + 1) * 32]);
                    h
                })
                .collect()
        };
        Some((to_hashes(&commit), to_hashes(&work)))
    }

    pub fn gemm(a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
        let n = dim as usize;
        let mut c = vec![0i32; n * n];
        let rc = unsafe { pearlite_cuda_gemm(a.as_ptr(), b.as_ptr(), c.as_mut_ptr(), dim as i32) };
        assert_eq!(rc, 0, "CUDA INT8 GEMM failed with code {rc}");
        c
    }

    pub fn gemm_batch(a: &[i8], b: &[i8], dim: u32, count: usize) -> Vec<i32> {
        let n = dim as usize;
        let mut c = vec![0i32; n * n * count];
        let rc = unsafe {
            pearlite_cuda_gemm_batch(
                a.as_ptr(),
                b.as_ptr(),
                c.as_mut_ptr(),
                dim as i32,
                count as i32,
            )
        };
        assert_eq!(rc, 0, "CUDA INT8 GEMM batch failed with code {rc}");
        c
    }
}

/// Total PoUW attempts (one GEMM plus its hashing) performed by this process.
/// Diagnostic only: lets miners report an effective PRLT H/s.
static MINE_ATTEMPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn mining_attempts() -> u64 {
    MINE_ATTEMPTS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn pack_i8_to_u32(data: &[i8]) -> Vec<u32> {
    data.chunks(4)
        .map(|chunk| {
            let mut word = 0u32;
            for (i, &val) in chunk.iter().enumerate() {
                word |= ((val as u8) as u32) << (i * 8);
            }
            word
        })
        .collect()
}

pub fn gemm_cpu(a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
    let n = dim as usize;
    let mut c = vec![0i32; n * n];
    for r in 0..n {
        for col in 0..n {
            c[r * n + col] = compute_spot_check_dot(a, b, dim, r as u32, col as u32);
        }
    }
    c
}

pub struct MineParams {
    pub height: u64,
    pub prev_hash: Hash,
    pub merkle_root: Hash,
    pub timestamp: u64,
    pub difficulty_target: Hash,
    pub mode: PouwMode,
    pub matrix_dim: u32,
    /// Optional easier threshold to stop at once reached (pool shares). The header
    /// still commits to `difficulty_target`; this only affects when mining stops.
    pub accept_target: Option<Hash>,
    /// Nonce to start searching from. Pool workers randomise this so repeated work
    /// on an unchanged template produces distinct shares instead of replays.
    pub nonce_start: u64,
}

/// Mine a valid PoUW block header by searching nonces until `work_hash <= difficulty_target`.
pub fn mine_header(backend: &ComputeBackend, params: MineParams) -> BlockHeader {
    mine_header_until(backend, params, &std::sync::atomic::AtomicBool::new(false))
        .expect("stop flag never set")
}

/// Like [`mine_header`], but returns `None` when `stop` is set by another
/// worker. Used by multi-threaded pool mining: several threads search different
/// nonce ranges on the same template and the first hit wins; the others see the
/// flag and return without submitting duplicate work.
pub fn mine_header_until(
    backend: &ComputeBackend,
    params: MineParams,
    stop: &std::sync::atomic::AtomicBool,
) -> Option<BlockHeader> {
    use std::sync::atomic::Ordering;
    let MineParams {
        height,
        prev_hash,
        merkle_root,
        timestamp,
        difficulty_target,
        mode,
        matrix_dim,
        accept_target,
        nonce_start,
    } = params;
    let accept = accept_target.unwrap_or(difficulty_target);
    let mut nonce = nonce_start;
    let n = matrix_dim as usize;
    // Nonces per backend call. One batched launch amortises the CUDA
    // launch/synchronise cost that dominates at 64x64. Tunable because the best
    // size depends on the card and the CPU feeding it.
    let batch = std::env::var("PEARLITE_MINE_BATCH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=4096).contains(n))
        .unwrap_or(64usize);
    let mat = n * n;

    // Reused across batches: allocating per batch showed up as a hot spot.
    let mut seeds: Vec<Hash> = vec![[0u8; 32]; batch];
    let mut a_all: Vec<i8> = vec![0i8; mat * batch];
    let mut b_all: Vec<i8> = vec![0i8; mat * batch];

    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }

        // Build the batch seeds: one header hash per nonce (cheap, 64-byte input).
        for (i, seed) in seeds.iter_mut().enumerate() {
            let nonce_i = nonce.wrapping_add(i as u64);
            let header = BlockHeader {
                height,
                prev_hash,
                merkle_root,
                timestamp,
                difficulty_target,
                nonce: nonce_i,
                pouw_cert: PouwCertificate {
                    mode: mode.clone(),
                    matrix_dim,
                    output_commitment: [0u8; 32],
                    spot_checks: vec![],
                    work_hash: [0u8; 32],
                },
            };
            *seed = header.work_seed();
        }

        // GPU fast path: matrix XOF, GEMMs, output commitments and work hashes
        // all run on the card. The CPU only derives the seeds.
        if let Some((commitments, work_hashes)) = backend.mine_batch_hashes(&seeds, matrix_dim) {
            MINE_ATTEMPTS.fetch_add(batch as u64, Ordering::Relaxed);
            for i in 0..batch {
                if work_hashes[i] <= accept {
                    // Never submit unverified GPU output: re-derive the winning
                    // attempt with the CPU reference and compare.
                    let mut a = vec![0i8; mat];
                    let mut b = vec![0i8; mat];
                    generate_matrices_into(&seeds[i], matrix_dim, &mut a, &mut b);
                    let c = gemm_cpu(&a, &b, matrix_dim);
                    let commitment = hash_i32_output(&c);
                    let work_hash = compute_work_hash(&seeds[i], &commitment);
                    if commitment != commitments[i] || work_hash != work_hashes[i] {
                        eprintln!("mining: GPU commitment mismatch, skipping attempt");
                        continue;
                    }
                    let indices = derive_spot_check_indices(
                        &seeds[i],
                        &commitment,
                        matrix_dim,
                        SPOT_CHECK_COUNT,
                    );
                    let spot_checks = indices
                        .into_iter()
                        .map(|(row, col)| SpotCheck {
                            row,
                            col,
                            value: c[(row as usize) * n + (col as usize)],
                        })
                        .collect();
                    return Some(BlockHeader {
                        height,
                        prev_hash,
                        merkle_root,
                        timestamp,
                        difficulty_target,
                        nonce: nonce.wrapping_add(i as u64),
                        pouw_cert: PouwCertificate {
                            mode: mode.clone(),
                            matrix_dim,
                            output_commitment: commitment,
                            spot_checks,
                            work_hash,
                        },
                    });
                }
            }
            nonce = nonce.wrapping_add(batch as u64);
            continue;
        }

        // CPU reference path (non-CUDA backends).
        for i in 0..batch {
            generate_matrices_into(
                &seeds[i],
                matrix_dim,
                &mut a_all[i * mat..(i + 1) * mat],
                &mut b_all[i * mat..(i + 1) * mat],
            );
        }
        let all = backend.gemm_int8_batch(&a_all, &b_all, matrix_dim, batch);
        MINE_ATTEMPTS.fetch_add(batch as u64, Ordering::Relaxed);
        for i in 0..batch {
            let c = &all[i * mat..(i + 1) * mat];
            let commitment = hash_i32_output(c);
            let work_hash = compute_work_hash(&seeds[i], &commitment);
            if work_hash <= accept {
                let indices =
                    derive_spot_check_indices(&seeds[i], &commitment, matrix_dim, SPOT_CHECK_COUNT);
                let spot_checks = indices
                    .into_iter()
                    .map(|(row, col)| SpotCheck {
                        row,
                        col,
                        value: c[(row as usize) * n + (col as usize)],
                    })
                    .collect();

                let mut header = BlockHeader {
                    height,
                    prev_hash,
                    merkle_root,
                    timestamp,
                    difficulty_target,
                    nonce: nonce.wrapping_add(i as u64),
                    pouw_cert: PouwCertificate {
                        mode: mode.clone(),
                        matrix_dim,
                        output_commitment: commitment,
                        spot_checks,
                        work_hash,
                    },
                };
                header.pouw_cert.output_commitment = commitment;
                return Some(header);
            }
        }
        nonce = nonce.wrapping_add(batch as u64);
    }
}

pub struct BenchmarkReport {
    pub backend_desc: String,
    pub dim: u32,
    pub iters: u32,
    pub total_secs: f64,
    pub gops: f64,
    pub bit_exact_cpu_match: bool,
}

/// Benchmark INT8 GEMM on the active compute backend and verify bit-exactness against CPU.
pub fn run_benchmark(backend: &ComputeBackend, dim: u32, iters: u32) -> BenchmarkReport {
    let seed = [42u8; 32];
    let (a, b) = generate_matrices(&seed, dim);

    // Warmup + CPU reference check
    let gpu_out = backend.gemm_int8(&a, &b, dim);
    let cpu_out = gemm_cpu(&a, &b, dim);
    let bit_exact_cpu_match = gpu_out == cpu_out;

    let start = Instant::now();
    for _ in 0..iters {
        let _ = backend.gemm_int8(&a, &b, dim);
    }
    let total_secs = start.elapsed().as_secs_f64();
    let ops_per_iter = 2.0 * (dim as f64).powi(3);
    let gops = (ops_per_iter * (iters as f64)) / total_secs / 1e9;

    BenchmarkReport {
        backend_desc: backend.description(),
        dim,
        iters,
        total_secs,
        gops,
        bit_exact_cpu_match,
    }
}

/// Full verification of a block's PoUW certificate: re-executes the entire GEMM
/// (CPU reference implementation) and checks the output commitment, then applies
/// the standard certificate and difficulty checks.
///
/// Block acceptance (`storage::ChainStore::commit_block`) already runs this, so
/// `node verify` mainly re-audits historical blocks from disk.
pub fn verify_pouw_full(_backend: &ComputeBackend, header: &consensus::BlockHeader) -> Result<()> {
    consensus::verify_pouw_full(header)
}

/// Execute a multi-layer deterministic INT8 compute job on the active GPU/CPU backend.
/// Returns `(output_hash, final_output_i32, per_layer_roots)`.
pub fn execute_compute_job(
    backend: &ComputeBackend,
    payload: &ComputeJobPayload,
) -> (Hash, Vec<i32>, Vec<Hash>) {
    let mut current_b = payload.input_b.clone();
    let mut layer_roots = Vec::with_capacity(payload.layers as usize);
    let mut last_c = Vec::new();
    let layers = payload.layers.max(1);

    for _ in 0..layers {
        last_c = backend.gemm_int8(&payload.weights_a, &current_b, payload.dim);
        layer_roots.push(hash_i32_output(&last_c));
        current_b = last_c.iter().map(|&v| (v >> 8) as i8).collect();
    }

    let output_hash = *layer_roots.last().expect("layers > 0");
    (output_hash, last_c, layer_roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forged_commitment_passes_light_check_but_fails_full_check() {
        let backend = ComputeBackend::new_auto();
        let dim = consensus::POUW_MATRIX_DIM;
        // Easy target so the forged work_hash clears the difficulty check.
        let target = [0xffu8; 32];

        // Forge: choose a commitment, derive the indices from it, and compute only
        // the sampled dot products (mathematically consistent, but not the real GEMM).
        let mut header = consensus::BlockHeader {
            height: 1,
            prev_hash: [0u8; 32],
            merkle_root: [7u8; 32],
            timestamp: 1_700_000_000,
            difficulty_target: target,
            nonce: 0,
            pouw_cert: consensus::PouwCertificate {
                mode: consensus::PouwMode::FallbackGemm,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };
        let seed = header.work_seed();
        let (a, b) = consensus::generate_matrices(&seed, dim);
        let commitment = [0x42u8; 32];
        let indices = consensus::derive_spot_check_indices(
            &seed,
            &commitment,
            dim,
            consensus::SPOT_CHECK_COUNT,
        );
        header.pouw_cert.spot_checks = indices
            .into_iter()
            .map(|(row, col)| consensus::SpotCheck {
                row,
                col,
                value: consensus::compute_spot_check_dot(&a, &b, dim, row, col),
            })
            .collect();
        header.pouw_cert.output_commitment = commitment;
        header.pouw_cert.work_hash = consensus::compute_work_hash(&seed, &commitment);

        assert!(
            consensus::verify_pouw_certificate(&header).is_ok(),
            "light verification is fooled by a forged commitment"
        );
        let err = verify_pouw_full(&backend, &header).unwrap_err().to_string();
        assert!(
            err.contains("commitment mismatch"),
            "full verification must catch it, got: {err}"
        );
    }

    #[test]
    fn test_backend_matches_cpu_exact() {
        let backend = ComputeBackend::new_auto();
        assert!(run_benchmark(&backend, 32, 1).bit_exact_cpu_match);
        // Non-multiple of 16 tile size
        assert!(run_benchmark(&backend, 37, 1).bit_exact_cpu_match);
        // Ragged edges across multiple 64-wide workgroup blocks
        assert!(run_benchmark(&backend, 65, 1).bit_exact_cpu_match);
        assert!(run_benchmark(&backend, 100, 1).bit_exact_cpu_match);
    }

    #[test]
    fn test_batched_gemm_matches_individual_calls() {
        let backend = ComputeBackend::new_auto();
        let dim = consensus::POUW_MATRIX_DIM;
        let mat = (dim as usize) * (dim as usize);
        let count = 8usize;
        let mut a = Vec::with_capacity(mat * count);
        let mut b = Vec::with_capacity(mat * count);
        for i in 0..count {
            let mut seed = [0u8; 32];
            seed[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let (x, y) = generate_matrices(&seed, dim);
            a.extend_from_slice(&x);
            b.extend_from_slice(&y);
        }
        let batched = backend.gemm_int8_batch(&a, &b, dim, count);
        assert_eq!(batched.len(), mat * count);
        for i in 0..count {
            let start = i * mat;
            // Each batched output equals the CPU reference for that matrix pair.
            let cpu = gemm_cpu(&a[start..start + mat], &b[start..start + mat], dim);
            assert_eq!(
                &batched[start..start + mat],
                cpu.as_slice(),
                "batched matrix {i} differs from CPU reference"
            );
        }
        // A batch of one must equal the single-call path.
        let single = backend.gemm_int8(&a[..mat], &b[..mat], dim);
        let one = backend.gemm_int8_batch(&a[..mat], &b[..mat], dim, 1);
        assert_eq!(single, one);
    }

    /// The CUDA mining pipeline (XOF matrices, GEMM, output hash, work hash)
    /// must match the CPU reference bit-for-bit, or the chain would reject
    /// shares.
    #[cfg(feature = "cuda")]
    #[test]
    fn test_cuda_mine_batch_matches_cpu() {
        extern "C" {
            fn pearlite_cuda_debug_xof(seed: *const u8, n: i32, out: *mut u8) -> i32;
            fn pearlite_cuda_debug_hash(c: *const i32, out: *mut u8) -> i32;
            fn pearlite_cuda_debug_blake3_64(input: *const u8, out: *mut u8) -> i32;
            fn pearlite_cuda_debug_hash_bytes(input: *const u8, len: i32, out: *mut u8) -> i32;
        }
        // Bisect the generic hash across chunk/tree boundaries.
        {
            let input: Vec<u8> = (0..16402usize)
                .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
                .collect();
            let mut gpu = [0u8; 32];
            let rc =
                unsafe { pearlite_cuda_debug_hash_bytes(input.as_ptr(), 16402, gpu.as_mut_ptr()) };
            assert_eq!(rc, 0, "b3 hash rc");
            assert_eq!(gpu, *blake3::hash(&input).as_bytes(), "b3 hash bytes");
        }
        // Same generic kernel over the real commitment input (prefix + output).
        {
            let mut input = Vec::with_capacity(16402);
            input.extend_from_slice(b"PRLT-I32-OUTPUT-V1");
            for v in 0..4096i32 {
                input.extend_from_slice(&v.to_le_bytes());
            }
            let mut gpu = [0u8; 32];
            let rc =
                unsafe { pearlite_cuda_debug_hash_bytes(input.as_ptr(), 16402, gpu.as_mut_ptr()) };
            assert_eq!(rc, 0);
            let expect = {
                let mut h = blake3::Hasher::new();
                h.update(&input);
                *h.finalize().as_bytes()
            };
            assert_eq!(gpu, expect, "b3 hash prefixed");
        }
        // Primitive check first: BLAKE3 of one 64-byte block.
        let mut block = [0u8; 64];
        for (i, b) in block.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut primitive = [0u8; 32];
        assert_eq!(
            unsafe { pearlite_cuda_debug_blake3_64(block.as_ptr(), primitive.as_mut_ptr()) },
            0
        );
        assert_eq!(primitive, *blake3::hash(&block).as_bytes(), "b3 primitive");
        let backend = ComputeBackend::new_auto();
        if !matches!(backend, ComputeBackend::Cuda) {
            return;
        }
        let dim = consensus::POUW_MATRIX_DIM;
        let seeds: Vec<Hash> = (0..3u64)
            .map(|i| {
                let mut s = [0u8; 32];
                s[..8].copy_from_slice(&i.to_le_bytes());
                s
            })
            .collect();

        // Isolate the XOF: GPU bytes must equal the CPU matrix bytes.
        let mut xof = vec![0u8; 2 * 64 * 64];
        let rc =
            unsafe { pearlite_cuda_debug_xof(seeds[0].as_ptr(), dim as i32, xof.as_mut_ptr()) };
        assert_eq!(rc, 0);
        let (a, b) = generate_matrices(&seeds[0], dim);
        assert_eq!(&xof[..4096], bytemuck::cast_slice::<i8, u8>(&a), "xof A");
        assert_eq!(&xof[4096..], bytemuck::cast_slice::<i8, u8>(&b), "xof B");

        // Isolate the output hash.
        let c = gemm_cpu(&a, &b, dim);
        let mut gpu_commit = [0u8; 32];
        let rc = unsafe { pearlite_cuda_debug_hash(c.as_ptr(), gpu_commit.as_mut_ptr()) };
        assert_eq!(rc, 0);
        assert_eq!(gpu_commit, hash_i32_output(&c), "output hash");

        let (commitments, work_hashes) =
            backend.mine_batch_hashes(&seeds, dim).expect("cuda batch");
        for i in 0..seeds.len() {
            let (a, b) = generate_matrices(&seeds[i], dim);
            let c = gemm_cpu(&a, &b, dim);
            let commitment = hash_i32_output(&c);
            assert_eq!(commitments[i], commitment, "commitment {i}");
            assert_eq!(
                work_hashes[i],
                compute_work_hash(&seeds[i], &commitment),
                "work hash {i}"
            );
        }
    }

    #[test]
    fn test_compute_job_determinism() {
        let backend = ComputeBackend::new_auto();
        let dim = 16u32;
        let (a, b) = generate_matrices(&[7u8; 32], dim);
        let payload = ComputeJobPayload {
            dim,
            layers: 3,
            weights_a: a,
            input_b: b,
        };
        let (gpu_hash, gpu_out, gpu_roots) = execute_compute_job(&backend, &payload);
        let (cpu_hash, cpu_out, cpu_roots) =
            execute_compute_job(&ComputeBackend::CpuFallback, &payload);
        assert_eq!(gpu_hash, cpu_hash);
        assert_eq!(gpu_out, cpu_out);
        assert_eq!(gpu_roots, cpu_roots);
        assert_eq!(gpu_hash, *gpu_roots.last().unwrap());
    }
}
