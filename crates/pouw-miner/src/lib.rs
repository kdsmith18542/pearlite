use anyhow::Result;
use consensus::{
    compute_spot_check_dot, compute_work_hash, derive_spot_check_indices, generate_matrices,
    BlockHeader, PouwCertificate, PouwMode, SpotCheck, SPOT_CHECK_COUNT,
};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::Instant;
use utxo::Hash;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct GemmParams {
    dim: u32,
}

/// Reusable GPU buffers for a fixed `dim`, so mining loops don't re-allocate every nonce.
struct GemmBuffers {
    dim: u32,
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

    /// Compute C = A * B (N x N, INT8 -> INT32) using GPU (if available) or CPU fallback.
    pub fn gemm_int8(&self, a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
        match self {
            Self::Wgpu(gpu) => {
                let device = &gpu.device;
                let queue = &gpu.queue;
                let pipeline = &gpu.pipeline;
                let n = dim as usize;
                let count = n * n;
                let a_packed = pack_i8_to_u32(a);
                let b_packed = pack_i8_to_u32(b);
                let out_size = (count * std::mem::size_of::<i32>()) as u64;

                // Serialize access and reuse buffers across calls (mining loops call this per nonce).
                let mut cache = gpu.buffers.lock().unwrap();
                if cache.as_ref().is_none_or(|bufs| bufs.dim != dim) {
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

                let mut encoder =
                    device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                {
                    let mut pass =
                        encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &bufs.bind_group, &[]);
                    let wg = dim.div_ceil(64);
                    pass.dispatch_workgroups(wg, wg, 1);
                }
                encoder.copy_buffer_to_buffer(&bufs.c, 0, &bufs.staging, 0, out_size);
                queue.submit(Some(encoder.finish()));

                let slice = bufs.staging.slice(..);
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
            #[cfg(feature = "cuda")]
            Self::Cuda => cuda::gemm(a, b, dim),
            Self::CpuFallback => gemm_cpu(a, b, dim),
        }
    }
}

#[cfg(feature = "cuda")]
mod cuda {
    use std::sync::Mutex;

    extern "C" {
        fn pearlite_cuda_available() -> i32;
        fn pearlite_cuda_gemm(a: *const i8, b: *const i8, c: *mut i32, n: i32) -> i32;
    }

    // The device scratch buffers are process-global, so serialize GEMM calls.
    static CUDA_LOCK: Mutex<()> = Mutex::new(());

    pub fn available() -> bool {
        unsafe { pearlite_cuda_available() == 1 }
    }

    pub fn gemm(a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
        let _guard = CUDA_LOCK.lock().unwrap();
        let n = dim as usize;
        let mut c = vec![0i32; n * n];
        let rc = unsafe { pearlite_cuda_gemm(a.as_ptr(), b.as_ptr(), c.as_mut_ptr(), dim as i32) };
        assert_eq!(rc, 0, "CUDA INT8 GEMM failed with code {rc}");
        c
    }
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
}

/// Mine a valid PoUW block header by searching nonces until `work_hash <= difficulty_target`.
pub fn mine_header(backend: &ComputeBackend, params: MineParams) -> BlockHeader {
    let MineParams {
        height,
        prev_hash,
        merkle_root,
        timestamp,
        difficulty_target,
        mode,
        matrix_dim,
        accept_target,
    } = params;
    let accept = accept_target.unwrap_or(difficulty_target);
    let mut nonce = 0u64;
    let n = matrix_dim as usize;

    loop {
        let mut header = BlockHeader {
            height,
            prev_hash,
            merkle_root,
            timestamp,
            difficulty_target,
            nonce,
            pouw_cert: PouwCertificate {
                mode: mode.clone(),
                matrix_dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };

        let seed = header.work_seed();
        let (a, b) = generate_matrices(&seed, matrix_dim);
        let c = backend.gemm_int8(&a, &b, matrix_dim);

        let mut h = blake3::Hasher::new();
        for v in &c {
            h.update(&v.to_le_bytes());
        }
        let commitment = *h.finalize().as_bytes();
        let work_hash = compute_work_hash(&seed, &commitment);

        if work_hash <= accept {
            let indices =
                derive_spot_check_indices(&seed, &commitment, matrix_dim, SPOT_CHECK_COUNT);
            let spot_checks = indices
                .into_iter()
                .map(|(row, col)| SpotCheck {
                    row,
                    col,
                    value: c[(row as usize) * n + (col as usize)],
                })
                .collect();

            header.pouw_cert.output_commitment = commitment;
            header.pouw_cert.spot_checks = spot_checks;
            header.pouw_cert.work_hash = work_hash;
            return header;
        }
        nonce += 1;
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

/// Commit to a GEMM output the same way `mine_header` does.
fn commitment_of(output: &[i32]) -> Hash {
    let mut h = blake3::Hasher::new();
    for v in output {
        h.update(&v.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

/// Full (O(N^3)) verification of a block's PoUW certificate: re-executes the
/// entire GEMM and checks the output commitment, not just the sampled spot checks.
///
/// The light `consensus::verify_pouw_certificate` path cannot detect a miner that
/// forges a commitment and then computes only the derived spot-check dot products.
/// This function does, and is what `node verify` runs over the chain.
pub fn verify_pouw_full(backend: &ComputeBackend, header: &consensus::BlockHeader) -> Result<()> {
    consensus::verify_pouw_certificate(header)?;

    let seed = header.work_seed();
    let dim = header.pouw_cert.matrix_dim;
    let (a, b) = consensus::generate_matrices(&seed, dim);
    let output = backend.gemm_int8(&a, &b, dim);
    let expected = commitment_of(&output);
    anyhow::ensure!(
        expected == header.pouw_cert.output_commitment,
        "full GEMM commitment mismatch at height {}",
        header.height
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeJobPayload {
    pub dim: u32,
    pub layers: u32,
    pub weights_a: Vec<i8>,
    pub input_b: Vec<i8>,
}

impl ComputeJobPayload {
    pub fn model_hash(&self) -> Hash {
        let mut h = blake3::Hasher::new();
        h.update(&self.dim.to_le_bytes());
        h.update(&self.layers.to_le_bytes());
        let bytes: &[u8] = bytemuck::cast_slice(&self.weights_a);
        h.update(bytes);
        *h.finalize().as_bytes()
    }

    pub fn input_hash(&self) -> Hash {
        let bytes: &[u8] = bytemuck::cast_slice(&self.input_b);
        *blake3::hash(bytes).as_bytes()
    }
}

/// Execute a multi-layer deterministic INT8 compute job on the active GPU/CPU backend.
/// Returns `(output_hash, final_output_i32)`.
pub fn execute_compute_job(
    backend: &ComputeBackend,
    payload: &ComputeJobPayload,
) -> (Hash, Vec<i32>) {
    let mut current_b = payload.input_b.clone();
    let mut last_c = Vec::new();
    let layers = payload.layers.max(1);

    for _ in 0..layers {
        last_c = backend.gemm_int8(&payload.weights_a, &current_b, payload.dim);
        current_b = last_c.iter().map(|&v| (v >> 8) as i8).collect();
    }

    let mut h = blake3::Hasher::new();
    for v in &last_c {
        h.update(&v.to_le_bytes());
    }
    (*h.finalize().as_bytes(), last_c)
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
        let (gpu_hash, gpu_out) = execute_compute_job(&backend, &payload);
        let (cpu_hash, cpu_out) = execute_compute_job(&ComputeBackend::CpuFallback, &payload);
        assert_eq!(gpu_hash, cpu_hash);
        assert_eq!(gpu_out, cpu_out);
    }
}
